#!/usr/bin/env bash
# Run after cargo build with pi, rg and Python 3.11+ on PATH. Codex, Claude and agy are tested if installed.
set -euo pipefail

tests=$(cd "$(dirname "$0")" && pwd -P)
ma="${CARGO_TARGET_DIR:-target}/debug/ma"
[[ "$ma" = /* ]] || ma="$PWD/$ma"
pi=$(command -v pi)
root=$(mktemp -d /tmp/ma-launch.XXXXXXXX)
mkdir "$root/bin" "$root/home" "$root/project" "$root/pi" "$root/project/second repo"
ln -s "$pi" "$root/bin/pi"
# Exercise Pi's shipped timed dialog without calling a model.
example="${PI_TIMED_CONFIRM:-$(python3 -c 'import pathlib,sys; print(pathlib.Path(sys.argv[1]).resolve().parents[1] / "libexec/pi/examples/extensions/timed-confirm.ts")' "$pi")}"
if [[ -f "$example" ]]; then
    mkdir -p "$root/pi/extensions"
    ln -s "$example" "$root/pi/extensions/timed-confirm.ts"
fi
export XDG_STATE_HOME="$root/state" XDG_CACHE_HOME="$root/cache"
export HOME="$root/home" PI_CODING_AGENT_DIR="$root/pi" PI_OFFLINE=1
export REX_SERVER="unix://$root/no-rex.sock"
unset REX_CLIENT REX_SESSION REX_BLOCK PI_CODING_AGENT_SESSION_DIR
unset OPENAI_API_KEY CODEX_API_KEY OPENAI_BASE_URL MAESTRO_TEST_MISSING_KEY MAESTRO_DELEGATION
unset AGY_ADC_AUTH GEMINI_API_KEY GOOGLE_API_KEY GOOGLE_APPLICATION_CREDENTIALS GOOGLE_GEMINI_BASE_URL
export CODEX_HOME="$root/codex"
export CLAUDE_CONFIG_DIR="$root/claude" CLAUDE_CODE_TMPDIR="$root/tmp"
mkdir "$CLAUDE_CONFIG_DIR" "$CLAUDE_CODE_TMPDIR"
export XDG_CONFIG_HOME="$root/config" XDG_DATA_HOME="$root/data"
unset ANTHROPIC_AUTH_TOKEN CLAUDE_CODE_OAUTH_TOKEN CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR
unset CLAUDE_CODE_USE_BEDROCK CLAUDE_CODE_USE_VERTEX CLAUDE_CODE_USE_FOUNDRY
export CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1
export ANTHROPIC_BASE_URL=http://127.0.0.1:1 ANTHROPIC_API_KEY=isolated
mkdir -p "$CODEX_HOME" "$HOME/.agents/skills/model" "$root/project/.agents/skills/shine"
printf '%s\n' '---' 'name: model' 'description: User test skill' '---' 'User skill marker.' >"$HOME/.agents/skills/model/SKILL.md"
printf '%s\n' '---' 'name: shine' 'description: Project test skill' '---' 'Project skill marker.' >"$root/project/.agents/skills/shine/SKILL.md"
printf '%s\n' 'Project context marker.' >"$root/project/AGENTS.md"
printf '%s\n' 'file body marker' >"$root/project/sample file.txt"
printf '%s\n' 'model_provider="isolated"' 'model_reasoning_effort="high"' '[model_providers.isolated]' 'name="isolated"' 'base_url="http://127.0.0.1:1/v1"' 'wire_api="responses"' >"$CODEX_HOME/config.toml"
printf '%s\n' '{"providers":{"isolated":{"baseUrl":"http://127.0.0.1:1/v1","api":"openai-completions","apiKey":"isolated","models":[{"id":"offline"},{"id":"alternative","reasoning":true}]}}}' >"$PI_CODING_AGENT_DIR/models.json"
printf '%s\n' '{"defaultProvider":"isolated","defaultModel":"offline","retry":{"enabled":true,"baseDelayMs":30000}}' >"$PI_CODING_AGENT_DIR/settings.json"

cleanup() {
    # Only the workers in this test's private directory can receive an end request.
    python3 - "$root/state/maestro" <<'PY'
import json
import pathlib
import socket
import sys

for path in pathlib.Path(sys.argv[1]).glob("*.sock"):
    for action in ("Abort", "End"):
        with socket.socket(socket.AF_UNIX) as sock:
            sock.settimeout(10)
            sock.connect(str(path))
            reader = sock.makefile("rb")
            status = json.loads(reader.readline())
            assert path.name == status["agent"] + "-" + status["worker"] + ".sock"
            if status["state"] == "blocked" or action == "End":
                with socket.socket(socket.AF_UNIX) as stop:
                    stop.settimeout(5)
                    stop.connect(str(path.with_suffix(".stop")))
                    control = stop.makefile("rb")
                    assert json.loads(control.readline())["worker"] == status["worker"]
                    stop.sendall(b'"stop"\n')
                    assert json.loads(control.readline()) is True
                break
            if status["state"] == "working":
                sock.sendall(json.dumps(action).encode() + b"\n")
                assert json.loads(reader.readline()) is True
            reader.close()
PY
    rm -r "$root"
}
trap cleanup EXIT

cd "$root"
worker=$(PATH="$root/bin:/usr/bin:/bin" "$ma" new --cwd project)
cd "$root/project"
"$ma" ls | awk -F '\t' -v id="$worker" '$1 == "Pi" && $5 == id && length($6) == 36 {
    found = ($3 == "project · " substr($6, 1, 8) && $4 ~ /\/project$/)
} END {exit !found}'

python3 - "$ma" "$worker" <<'PY'
import fcntl
import json
import os
import pathlib
import pty
import re
import select
import shutil
import signal
import socket
import struct
import subprocess
import sys
import termios
import time

ma, worker = sys.argv[1:]
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 110, 0, 0))
original_modes = termios.tcgetattr(slave)
ui = subprocess.Popen([ma], stdin=slave, stdout=slave, stderr=slave, process_group=0)


screen = {}


def expect(text, keys=b"", timeout=6):
    os.write(master, keys)
    data = b""
    until = time.monotonic() + timeout
    while time.monotonic() < until:
        assert ui.poll() is None, ("unexpected exit", text)
        if select.select([master], [], [], 0.1)[0]:
            data += os.read(master, 16384)
            visible = re.sub(rb"\x1b\[[0-9;?]*[a-zA-Z]", b"", data)
            # Ratatui redraws changed cells only. Cursor moves can split even one word.
            painted = re.sub(rb"\x1b\[[0-9;?]*[a-zA-GI-Z]", b"", data)
            updated = {}
            for row, col, run in re.findall(rb"\x1b\[(\d+);(\d+)H([^\x1b]+)", painted):
                cells = updated.get(row, screen.get(row, " " * 110))
                start = int(col) - 1
                value = run.decode("utf-8", "ignore")
                updated[row] = cells[:start] + value + cells[start + len(value):]
            if text.encode() in visible or any(
                text in cells and text not in screen.get(row, "") for row, cells in updated.items()
            ):
                screen.update(updated)
                return
    raise AssertionError((text, data[-700:]))


def check_model(agent, worker, conversation, model, effort, mode=None):
    path = pathlib.Path(os.environ["XDG_STATE_HOME"]) / "maestro" / (agent + "-" + worker[7:] + ".sock")
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(4)
        sock.connect(str(path))
        reader = sock.makefile("rb")
        status = json.loads(reader.readline())
        assert status["id"] == conversation and status["worker"] == worker[7:]
        if agent == "pi":
            assert status["permissions"] is None
        elif mode:
            assert status["permissions"]["current"] == mode, status["permissions"]
        # Knowing the worker path and UUID does not make this process an agent tool.
        sock.sendall(b'"ParentContext"\n')
        assert json.loads(reader.readline()) is False
        reader.close()
        assert status["model"]["id"] == model and status["model"]["effort"] == effort, status["model"]


def delegation(agent, title, query):
    agents = ["pi", "codex", "claude", "agy"]
    index = agents.index(agent)
    down = b"\x1b[B"
    expect("Delegation · this chat", b"/delegation\r")
    expect("Choose at least one child model", b" \r")
    expect("Ask first", down + b" ")
    expect("Review and edit", down + b" ")
    expect(title, down * (1 + index) + b" ", timeout=12)
    expect("Delegation · this chat", query + b"\r")
    if agent == "pi":
        expect("Low", b"e")
        expect("Alternative · High", b"high\r")
    expect("Select at least one file", b"\r")
    expect("sample file.txt", down * (len(agents) - index) + b" smpl")
    expect("Select files… (1)", b"\r")
    expect("Delegation enabled", b"\r")


def spawn(agent):
    down = b"\x1b[B"
    expect("/spawn · this conversation", b"parent draft\x10spawn\r")
    expect("Select at least one file", b"\r")
    expect("Allowed child models", b" ")
    expect("/spawn · this conversation", b"\r")
    if agent == "pi":
        expect("Allowed files", down * 2 + b" ")
    else:
        expect("Parent permissions prevent edits", down + b" ")
        expect("Allowed files", down + b" ")
    expect("(1) sample file.txt", b"smpl\r")
    expect("Enter a task", b"\r")
    expect("Check the example", down + b"Check the example")
    if agent == "claude":
        expect("Ctrl+G review", b"\r")
        expect("Trust Claude Code for this private copy?", b"\x07")
        expect("Task submitted", down + b"\r", timeout=15)
    else:
        expect("Task submitted", b"\r", timeout=15)
    expect("Reviewing", timeout=8)
    expect("Workers · this conversation", b"\x10workers\r")
    expect("Esc back to parent", b"\r")
    expect("parent draft", b"\x1b")
    expect("Workers · this conversation", b"\x10workers\r")
    expect("Keep running", b"x")
    expect("Workers · this conversation", b"\r")
    expect("Keep running", b"x")
    expect("Cancellation requested", down + b"\r")
    expect("Result pending", timeout=12)
    expect("Draft cleared", b"\x03")
    expect("End without collecting", b"/end\r")
    expect("managed", b"\r")
    expect("Workers · this conversation", b"/workers\r")
    expect("Enter send", b"\x1b")


def permissions(mode, *, live=False):
    expect("Permissions ·", b"/permissions\r")
    expect("Permissions: " + mode if live else "Write a prompt", mode.encode() + b"\r")


def bypass():
    expect("Permissions ·", b"/permissions\r")
    expect("Cancel", b"bypass\r")
    expect("Permissions: Bypass permissions", b"\x1b[B\r")


def effort(level, *, live=False):
    expect("Low", b"/effort\r")
    expect("next turn" if live else "Write a prompt", level.encode() + b"\r")


try:
    expect("New chat")
    # Pi has no native mode picker. An unmatched slash command stays literal.
    expect("Enter send", b"/permissions\r")
    expect("Draft cleared", b"\x03")
    def kill_cli(target, answer, **kwargs):
        return subprocess.run([ma, "kill", target], input=answer, text=True, capture_output=True, timeout=12, **kwargs)
    extra = subprocess.check_output([ma, "new"], text=True).strip()
    cancelled = kill_cli(extra, "\n")
    assert cancelled.returncode == 0 and "Keep running" in cancelled.stderr, cancelled
    assert extra in subprocess.check_output([ma, "ls"], text=True)
    assert kill_cli(extra[7:], "yes\n").returncode != 0
    assert kill_cli(extra, "yes\n", env=dict(os.environ, PI_CODING_AGENT_DIR=os.environ["HOME"] + "/other")).returncode != 0
    killed = kill_cli(extra, "yes\n")
    assert killed.returncode == 0 and "Stopped" in killed.stdout, killed
    assert extra not in subprocess.check_output([ma, "ls"], text=True)
    assert kill_cli(extra, "yes\n").returncode != 0

    # Pause the real Pi process, not its Maestro supervisor. Only touch this test's child.
    stuck = subprocess.check_output([ma, "new"], text=True).strip()
    path = pathlib.Path(os.environ["XDG_STATE_HOME"]) / "maestro" / ("pi-" + stuck[7:] + ".sock")
    with socket.socket(socket.AF_UNIX) as sock:
        sock.connect(str(path))
        status = json.loads(sock.makefile("rb").readline())
        assert status["id"] == stuck[7:] and status["worker"] == status["id"]
    supervisor = status["pid"]
    child = int(subprocess.check_output(["pgrep", "-P", str(supervisor)]))
    assert os.getsid(child) == supervisor
    os.kill(child, signal.SIGSTOP)
    try:
        listing = subprocess.run([ma, "ls"], capture_output=True, text=True, timeout=12, check=True)
        assert not listing.stderr and any(stuck in line and "unresponsive" in line for line in listing.stdout.splitlines()), listing
        started = time.monotonic()
        result = kill_cli(stuck, "yes\n")
        assert result.returncode == 0 and "Stopped" in result.stdout, result
        assert time.monotonic() - started >= 1.9
        assert not path.exists() and not path.with_suffix(".stop").exists()
    finally:
        try:
            if os.getsid(child) == supervisor:
                os.kill(child, signal.SIGCONT)
                raise AssertionError("The paused Pi child survived shutdown")
        except ProcessLookupError:
            pass
    assert worker in subprocess.check_output([ma, "ls"], text=True)
    expect("Alternative", b"/model\r")
    expect("Write a prompt", b"altrn\r")
    effort("high")
    expect("Enter send", b"$mdl\r")
    expect('file.txt"', b"inspect @smpl\r")
    expect("Draft cleared", b"\x03")
    expect("again to quit", b"\x03")
    expect("draft", b"\x1b[200~draft\x1b[201~")
    os.write(master, b"\x1a")
    deadline = time.monotonic() + 3
    while True:
        pid, status = os.waitpid(ui.pid, os.WUNTRACED | os.WNOHANG)
        if pid:
            break
        assert time.monotonic() < deadline, "Ctrl+Z did not suspend Maestro"
        time.sleep(0.02)
    assert os.WIFSTOPPED(status) and os.WSTOPSIG(status) == signal.SIGTSTP
    assert termios.tcgetattr(slave) == original_modes
    os.kill(ui.pid, signal.SIGCONT)
    expect("draft")
    assert not termios.tcgetattr(slave)[3] & termios.ICANON
    expect("Draft cleared", b"\x03")
    expect("repo/", b"original\x10prj\r")
    expect("Write a prompt", b"scnrp\r")
    expect("Path or search", b"other\x10prj\r")
    expect("original", b"\x1b[200~" + os.getcwdb() + b"\x1b[201~\r")
    expect("repo/", b"\x10prj\r")
    expect("other", b"scnrp\r")
    expect("project · ", b"\x10agnts\r")
    expect("Start Pi", b"n")
    expect("project · ", b"\x03")
    expect("managed", b"\r")
    expect("No adjustable effort", b"/effort\r")
    # A running Pi can offer models not visible to a new offline catalog process.
    catalog = pathlib.Path(os.environ["PI_CODING_AGENT_DIR"], "models.json")
    hidden = catalog.with_suffix(".bak")
    catalog.rename(hidden)
    try:
        expect("Alternative", b"/mdl\r")
        expect("next turn", b"altrn\r")
    finally:
        hidden.rename(catalog)
    check_model("pi", worker, worker[7:], "alternative", "high")
    expect("Low", b"unfinished\x10effort\r")
    expect("next turn", b"low\r")
    check_model("pi", worker, worker[7:], "alternative", "low")
    expect("Send or clear", b"\x10end\r")
    expect("Draft cleared", b"\x03")
    expect("End this Pi chat?", b"/end\r")
    expect("managed", b"\x03")
    expect("End this Pi chat?", b"/end\r")
    expect("managed", b"\r")
    if pathlib.Path(os.environ["PI_CODING_AGENT_DIR"], "extensions/timed-confirm.ts").exists():
        expect("Ctrl+G", b"\x1b[200~/timed\x1b[201~\r")
        expect("Confirmation", b"\x07")
        # A second reader can see the same request, but cannot replay a decision.
        path = pathlib.Path(os.environ["XDG_STATE_HOME"]) / "maestro" / ("pi-" + worker[7:] + ".sock")

        def worker_request(action):
            with socket.socket(socket.AF_UNIX) as sock:
                sock.settimeout(3)
                sock.connect(str(path))
                with sock.makefile("rb") as reader:
                    assert json.loads(reader.readline())["worker"] == worker[7:]
                    sock.sendall(json.dumps(action).encode() + b"\n")
                    return json.loads(reader.readline())

        frame = worker_request("Watch")
        assert frame["ticket"] and "Timed Confirmation" not in json.dumps(frame)
        assert any(worker in line and "blocked" in line for line in subprocess.check_output([ma, "ls"], text=True).splitlines())
        expect("Ctrl+G", b"\x1b")
        expect("Confirmation", b"\x07")
        expect("Enter send", b"\x1b[B\r")
        assert worker_request({"Decide": {"ticket": frame["ticket"], "choice": 1}}) is False
        # The native timeout exceeds Maestro's normal eight-second RPC deadline.
        expect("Ctrl+G", b"\x1b[200~/timed-select\x1b[201~\r")
        expect("Cancel", b"\x07")
        expect("expired", timeout=13)
        expect("history", b"\x1b")
        expect("Ctrl+G", b"\x1b[200~/timed-select\x1b[201~\r")
        expect("quit", b"\x1b")
        os.write(master, b"q")
        assert ui.wait(timeout=3) == 0
        ui = subprocess.Popen([ma], cwd="second repo", stdin=slave, stdout=slave, stderr=slave, process_group=0)
        expect("other")
        expect("blocked", b"\x10agents\r")
        expect("Ctrl+G", b"\t\r")
        expect("Cancel", b"\x07")
        expect("sion sent", b"\x1b[200~allow\x1b[201~\r")
        # A detached pre-acknowledgement draft stays locked, not automatically replayed.
        expect("managed", b"\x15")
    expect("User test skill", b"$mdl")
    expect("$model", b"\r")
    expect("sample file.txt", b"stream check @smpl")
    expect('file.txt"', b"\r")
    expect("retry 1", b"\r")
    expect("Pi is idle", b"\x03")
    saved = subprocess.check_output([ma, "show", worker], text=True)
    assert saved.count('You: $model stream check @"sample file.txt"') == 1
    assert "retry 1" not in saved and "User skill marker" not in saved
    session, = pathlib.Path(os.environ["PI_CODING_AGENT_DIR"]).glob("sessions/*/*_" + worker[7:] + ".jsonl")
    assert "User skill marker." in session.read_text() and "Project context marker." in session.read_text()
    assert "file body marker" not in session.read_text()
    sibling = subprocess.check_output([ma, "new", "--cwd", "second repo"], text=True).strip()
    listing = subprocess.check_output([ma, "ls"], text=True)
    assert worker in listing and sibling in listing
    expect("Offline", b"/agents\r")
    expect("2 live", b"\x1b")
    # Sort after both existing rows so the terminal emits the complete new label.
    pathlib.Path("zz-test").mkdir()
    other_worker = subprocess.check_output([ma, "new", "--cwd", "zz-test"], text=True).strip()
    expect("zz-test", b"\x10agents\r")
    expect("Keep running", b"/" + other_worker.encode() + b"\rK")
    expect("Saved history kept", b"\x1b[B\r")
    listing = subprocess.check_output([ma, "ls"], text=True)
    assert other_worker not in listing and sibling in listing and worker in listing
    expect("2 live", b"\x1b[C")
    expect("End this Pi chat?", b"/end\r")
    expect("Chat ended", b"\x1b[B\r")
    expect("Write a prompt", b"\x03")
    expect("Path or search", b"/prj\r")
    expect("Alternative · Low", b"\x1b[200~" + os.getcwdb() + b"\x1b[201~\r")
    expect("Draft cleared", b"\x03")
    expect("Delegation · this chat", b"unchanged\x10dlgt\r")
    expect("Review and edit", b"\x1b[B\x1b[B ")
    expect("unchanged", b"\x1b")
    expect("Draft cleared", b"\x03")
    delegation("pi", "Alternative", b"alternative")
    expect("retry 1", b"scope test\r")
    expect("Pi is idle", b"\x03")
    expect("Use /new", b"\x10delegation\r")
    spawn("pi")
    expect("End this Pi chat?", b"/end\r")
    expect("Chat ended", b"\x1b[B\r")
    if shutil.which("codex"):
        expect("· Agent", b"/agent\r")
        expect("GPT-6 Luna", b"cdx\r")
        expect("Write a prompt", b"gpt-6-luna\r")
        effort("low")
        expect("GPT-6 Sol", b"/model\r")
        expect("Write a prompt", b"6sol\r")
        expect("GPT-6 Luna", b"/model\r")
        expect("GPT-6 Luna · Low", b"6luna\r")
        permissions("Read-only")
        expect("Permissions ·", b"\x10permissions\r")
        expect("Cancel", b"bypass\r")
        expect("Write a prompt", b"\r")
        delegation("codex", "GPT-6 Luna", b"gpt-6-luna")
        expect("/shine", b"/shn")
        expect("$shine", b"\r")
        expect("Accepted by Codex", b"codex check\r")
        rows = subprocess.check_output([ma, "ls"], text=True).splitlines()
        row, = [line.split("\t") for line in rows if line.startswith("Codex\t")]
        assert row[4] != worker and len(row[5]) == 36
        # Codex acknowledges before it appends the skill and instruction records.
        deadline = time.monotonic() + 5
        while True:
            files = list(pathlib.Path(os.environ["CODEX_HOME"]).glob("sessions/*/*/*/*-" + row[5] + ".jsonl"))
            if files and "Project skill marker." in files[0].read_text():
                break
            assert time.monotonic() < deadline, "Missing Codex skill"
            time.sleep(0.05)
        assert "Project context marker." in files[0].read_text()
        expect("Low · idle", b"\x03")
        saved = subprocess.check_output([ma, "show", row[4]], text=True)
        assert saved.count("You: $shine codex check") == 1
        assert "skill marker" not in saved and "context marker" not in saved
        check_model("codex", row[4], row[5], "gpt-6-luna", "low", "ReadOnly")
        spawn("codex")
        permissions("Auto review", live=True)
        check_model("codex", row[4], row[5], "gpt-6-luna", "low", "Auto")
        permissions("Workspace write", live=True)
        permissions("Workspace write", live=True)
        expect("GPT-6 Sol", b"/model\r")
        expect("next turn", b"6sol\r")
        check_model("codex", row[4], row[5], "gpt-6-sol", "high")
        effort("xhigh", live=True)
        check_model("codex", row[4], row[5], "gpt-6-sol", "xhigh", "Workspace")
        expect("Accepted by Codex", b"SECOND check\r")
        deadline = time.monotonic() + 5
        while '"SECOND check"' not in files[0].read_text():
            assert time.monotonic() < deadline, "Missing second turn"
            time.sleep(0.05)
        expect("Extra High · idle", b"\x03")
        entries = [json.loads(line) for line in files[0].read_text().splitlines()]
        assert [e["payload"]["model"] for e in entries if e["type"] == "turn_context"] == [
            "gpt-6-luna", "gpt-6-sol",
        ]
        assert [e["payload"]["effort"] for e in entries if e["type"] == "turn_context"] == ["low", "xhigh"]
        assert [e["payload"]["sandbox_policy"]["type"] for e in entries if e["type"] == "turn_context"] == [
            "read-only", "workspace-write",
        ]
        other = dict(os.environ, CODEX_HOME=os.environ["HOME"] + "/other")
        listing = subprocess.run([ma, "ls"], env=other, text=True, capture_output=True, check=True)
        assert row[4] not in listing.stdout and "Skipped 1" in listing.stderr
        saved = subprocess.check_output([ma, "show", row[4]], text=True)
        assert saved.count("You: SECOND check") == 1
        expect("unfinished", b"\x1b[200~unfinished\x1b[201~")
        expect("SECOND", b"\x1b[A")
        expect("$shine", b"\x1b[A")
        expect("SECOND", b"\x1b[B")
        expect("unfinished", b"\x1b[B")
        expect("Draft cleared", b"\x03")
        assert subprocess.check_output([ma, "show", row[4]], text=True) == saved
        bypass()
        check_model("codex", row[4], row[5], "gpt-6-sol", "xhigh", "Bypass")
        expect("End this Codex chat?", b"/end\r")
        expect("Chat ended", b"\x1b[B\r")

        expect("Permissions · Codex · Workspace write", b"/permissions\r")
        expect("Write a prompt", b"\x1b")
        bypass()
        expect("Accepted by Codex", b"stop codex test\r")
        rows = subprocess.check_output([ma, "ls"], text=True).splitlines()
        active, = [line.split("\t") for line in rows if line.startswith("Codex\t")]
        assert active[1] == "working"
        check_model("codex", active[4], active[5], "gpt-6-sol", "xhigh", "Bypass")
        expect("Keep running", b"draft pending\x10kill\r")
        expect("Unsent draft", b"\x1b[B\r")
        assert active[4] not in subprocess.check_output([ma, "ls"], text=True)
        expect("Draft clear", b"\x03")
        expect("Write a prompt", b"/new\r")

        # A missing provider key makes Codex report systemError without a network request.
        with (pathlib.Path(os.environ["CODEX_HOME"]) / "config.toml").open("a") as config:
            config.write('env_key="MAESTRO_TEST_MISSING_KEY"\n')
        expect("Codex error", b"failed turn\r")
        rows = subprocess.check_output([ma, "ls"], text=True).splitlines()
        failed, = [line.split("\t") for line in rows if line.startswith("Codex\t")]
        assert failed[1] == "error"
        check_model("codex", failed[4], failed[5], "gpt-6-sol", "xhigh", "Workspace")
        saved = subprocess.check_output([ma, "show", failed[4]], text=True)
        assert "Codex error:" in saved and "MAESTRO_TEST_MISSING_KEY" not in saved
        expect("End this Codex chat?", b"/end\r")
        expect("Chat ended", b"\x1b[B\r")
    if shutil.which("agy"):
        expect("· Agent", b"/agent\r")
        expect("agy login", b"anti\r")
        assert "Antigravity" not in subprocess.check_output([ma, "ls"], text=True)
    if shutil.which("claude"):
        # A parent trust decision must not enable a nested checkout's hooks.
        config = pathlib.Path(os.environ["CLAUDE_CONFIG_DIR"]) / ".claude.json"
        config.write_text(json.dumps({"projects": {str(pathlib.Path.cwd().parent): {"hasTrustDialogAccepted": True}}}))
        for marker in (".git", ".jj"):
            pathlib.Path(marker).mkdir()
            expect("· Agent", b"/agent\r")
            expect("Trust this project with Claude Code?", b"claude\r")
            expect("Write a prompt", b"trust\r")
            if marker == ".git":
                pathlib.Path(marker).rmdir()
        assert not list(config.parent.glob("projects/*/*.jsonl"))
        # When both paths resolve to one skill, Claude can list only its native name.
        skills_dir = config.parent / "skills"
        skills_dir.mkdir(exist_ok=True)
        shared = pathlib.Path.home() / ".agents/skills/shared"
        shared.mkdir()
        (shared / "SKILL.md").write_text("---\nname: shared\ndescription: Shared skill\n---\nShared skill marker.\n")
        (skills_dir / "shared").symlink_to(shared)
        expect("· Agent", b"/agent\r")
        expect("project hooks and start MCP servers", b"claude\r")
        expect("Claude Sonnet", b"\x1b[B\r")
        assert not json.loads(config.read_text())["projects"].get(os.getcwd(), {}).get("hasTrustDialogAccepted")
        expect("Write a prompt", b"sonnet\r")
        permissions("Plan")
        effort("low")
        delegation("claude", "Claude Sonnet", b"sonnet")
        expect("Project test skill", b"$shn")
        expect("$shine", b"\r")
        expect("retry 1", b"claude check\r")
        expect("Low · idle", b"\x03")
        rows = subprocess.check_output([ma, "ls"], text=True).splitlines()
        row, = [line.split("\t") for line in rows if line.startswith("Claude Code\t")]
        assert row[4] == "worker:" + row[5]
        other = dict(os.environ, CLAUDE_CONFIG_DIR=os.environ["HOME"] + "/other")
        listing = subprocess.run([ma, "ls"], env=other, text=True, capture_output=True, check=True)
        assert row[4] not in listing.stdout and "Skipped 1" in listing.stderr
        saved = subprocess.check_output([ma, "show", row[4]], text=True)
        assert saved.count("You: $shine claude check") == 1
        assert "skill marker" not in saved and "ma-project:" not in saved
        assert "interrupted" not in saved.lower() and "Project context marker." not in saved
        transcript, = pathlib.Path(os.environ["CLAUDE_CONFIG_DIR"]).glob("projects/*/" + row[5] + ".jsonl")
        assert "Project context marker." in transcript.read_text()
        assert "Project skill marker." in transcript.read_text()
        check_model("claude", row[4], row[5], "claude-sonnet-5-5", "low", "Plan")
        spawn("claude")
        permissions("Auto", live=True)
        permissions("Accept edits", live=True)
        expect("Claude Haiku", b"/model\r")
        expect("next turn", b"haiku\r")
        check_model("claude", row[4], row[5], "claude-haiku-5-5", "medium")
        effort("high", live=True)
        check_model("claude", row[4], row[5], "claude-haiku-5-5", "high", "AcceptEdits")
        expect("Shared skill", b"$shrd")
        expect("$shared", b"\r")
        expect("retry 1", b"check again\r")
        expect("High · idle", b"\x03")
        saved = subprocess.check_output([ma, "show", row[4]], text=True)
        assert saved.count("You: $shared check again") == 1
        assert saved.count("You: ") == 2 and "<local-command-" not in saved and "<command-name>" not in saved
        assert "Shared skill marker." in transcript.read_text() and "skill marker" not in saved
        expect("Claude Code chat?", b"/end\r")
        expect("Chat ended", b"\x1b[B\r")
        bypass()
        expect("retry 1", b"stop test\r")
        rows = subprocess.check_output([ma, "ls"], text=True).splitlines()
        row, = [line.split("\t") for line in rows if line.startswith("Claude Code\t")]
        check_model("claude", row[4], row[5], "claude-haiku-5-5", "high", "Bypass")
        expect("Keep running", b"/kill\r")
        expect("managed", b"\r")
        assert row[4] in subprocess.check_output([ma, "ls"], text=True)
        expect("Keep running", b"/kill\r")
        expect("Saved history kept", b"\x1b[B\r")
        assert row[4] not in subprocess.check_output([ma, "ls"], text=True)
        saved = subprocess.check_output([ma, "show", "--agent", "claude", row[5]], text=True)
        assert saved.count("You: stop test") == 1
        transcript, = pathlib.Path(os.environ["CLAUDE_CONFIG_DIR"]).glob("projects/*/" + row[5] + ".jsonl")
        assert any(json.loads(line).get("interruptedByCancel") for line in transcript.read_text().splitlines())
    expect("quit.", b"\x03")
    assert ui.poll() is None
    os.write(master, b"\x03")
    assert ui.wait(timeout=3) == 0
    if shutil.which("claude"):
        # A remembered model is not a permission grant, and confirmation must not submit.
        ui = subprocess.Popen([ma], stdin=slave, stdout=slave, stderr=slave, process_group=0)
        expect("Accept edits")
        expect("Trust this project with Claude Code?", b"$")
        expect("Write a prompt", b"\x1b")
        expect("Trust this project with Claude Code?", b"still a draft\r")
        expect("Press Enter", b"\x1b[B\r")
        assert "Claude Code" not in subprocess.check_output([ma, "ls"], text=True)
        expect("Write a prompt", b"\x03")
        os.write(master, b"\x03\x03")
        assert ui.wait(timeout=3) == 0
        config.write_text(json.dumps({"projects": {os.getcwd(): {"hasTrustDialogAccepted": True}}}))
        ui = subprocess.Popen([ma], stdin=slave, stdout=slave, stderr=slave, process_group=0)
        expect("Claude Code")
        expect("Claude Sonnet", b"/model\r")
        expect("Write a prompt", b"\x1b")
        os.write(master, b"\x03\x03")
        assert ui.wait(timeout=3) == 0
    if shutil.which("agy"):
        # agy's Gemini provider permits real ACP sessions against an unreachable loopback endpoint.
        agy = pathlib.Path.home() / ".gemini" / "antigravity-cli"
        agy.mkdir(parents=True, exist_ok=True)
        (agy / "settings.json").write_text('{"modelProvider":"gemini"}')
        env = {k: os.environ[k] for k in ("PATH", "HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME", "PI_CODING_AGENT_DIR")}
        env.update(GEMINI_API_KEY="isolated", GOOGLE_GEMINI_BASE_URL="http://127.0.0.1:1", TERM="xterm-256color")
        ui = subprocess.Popen([ma], env=env, stdin=slave, stdout=slave, stderr=slave, process_group=0)
        expect("New chat")
        expect("· Agent", b"\x10agent\r")
        expect("Gemini 3.1 Pro", b"anti\r")
        expect("Write a prompt", b"3.1-pro-low\r")
        permissions("Plan")
        effort("low")
        delegation("agy", "Gemini 3.1 Pro", b"3.1-pro-low")
        expect("User test skill", b"$mdl")
        expect("Write a prompt", b"\x1b")
        expect("/shine", b"/shn")
        expect("$shine", b"\r")
        expect("sample file.txt", b"inspect @smpl")
        expect('file.txt"', b"\r")
        expect("Sent to Antigravity worker", b"\r")
        def agy_ma(*args):
            return subprocess.check_output([ma, *args], env=env, text=True)
        row, = [l.split("\t") for l in agy_ma("ls").splitlines() if l.startswith("Antigravity\t")]
        transcript = agy / "brain" / row[5] / ".system_generated/logs/transcript.jsonl"
        steps = agy / "conversations" / (row[5] + ".db")
        deadline = time.monotonic() + 6
        while not transcript.is_file() or "SKILL.md" not in transcript.read_text():
            assert time.monotonic() < deadline, "Missing native Antigravity skill"
            time.sleep(0.05)
        native = transcript.read_text()
        assert str(pathlib.Path.cwd() / ".agents/skills/shine/SKILL.md") in native
        assert '/shine inspect @\\"sample file.txt\\"' in native and "file body marker" not in native
        expect("Low · idle", b"\x03")
        check_model("agy", row[4], row[5], "gemini-3.1-pro", "low", "Plan")
        spawn("agy")
        permissions("Accept edits", live=True)
        effort("high", live=True)
        check_model("agy", row[4], row[5], "gemini-3.1-pro", "high")
        expect("Gemini 4 Neon", b"/model\r")
        expect("next turn", b"4neon\r")
        effort("medium", live=True)
        check_model("agy", row[4], row[5], "gemini-4-neon", "medium", "AcceptEdits")
        expect("Gemini 3.1 Pro", b"/model\r")
        expect("next turn", b"3.1pro\r")
        check_model("agy", row[4], row[5], "gemini-3.1-pro", "high")
        saved = agy_ma("show", row[4])
        assert saved.count('You: $shine inspect @"sample file.txt"') == 1
        assert "SKILL.md" not in saved and "marker" not in saved
        expect("User test skill", b"$mdl")
        expect("$model", b"\r")
        skill_file = pathlib.Path.home() / ".agents/skills/model/SKILL.md"
        skill_file.unlink()
        expect("Not accepted", b"stale skill\r")
        assert "stale skill" not in agy_ma("show", row[4])
        expect("1 uncollected result", b"\x03/end\r")
        expect("show --agent agy", b"\x1b[B\r")
        assert b"Project context marker." in steps.read_bytes()
        assert b"file body marker" not in steps.read_bytes()
        assert row[4] not in agy_ma("ls")
        history = agy_ma("show", "--agent", "agy", row[5])
        assert history.count('You: $shine inspect @"sample file.txt"') == 1
        assert "marker" not in history and "SKILL.md" not in history and "METADATA" not in history
        wrong = subprocess.run([ma, "show", "--agent", "agy", row[5]], cwd="second repo",
                               env=env, text=True, capture_output=True, timeout=5)
        assert wrong.returncode != 0 and not wrong.stdout and "project" in wrong.stderr
        os.write(master, b"\x03\x03")
        assert ui.wait(timeout=3) == 0
    listing = subprocess.check_output([ma, "ls"], text=True)
    assert worker not in listing and sibling in listing
    other = dict(os.environ, PI_CODING_AGENT_DIR=os.environ["HOME"] + "/other")
    result = subprocess.run([ma, "ls"], env=other, text=True, capture_output=True, check=True)
    assert sibling not in result.stdout and "Skipped 1" in result.stderr
finally:
    if ui.poll() is None:
        os.kill(ui.pid, signal.SIGCONT)
        ui.terminate()
        ui.wait(timeout=3)
    os.close(master)
    os.close(slave)
PY
if [[ ${MAESTRO_AGENT_TOOLS:-} == 1 ]]; then
    python3 "$tests/delegate.py" "$ma"
fi
[[ ! -e "$root/no-rex.sock" ]]
[[ ! -e "$XDG_STATE_HOME/maestro/pi-${worker#worker:}.sock" ]]
