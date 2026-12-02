"""Read the real private GTK tree over MCP, including after input and service loss."""

import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time

from headless_smoke import Client, child_executable, initialize, point, poll, runtime_processes, snapshot, stopped_process


def private_helpers(runtime):
    assert runtime.parent == Path("/tmp") and runtime.name.startswith("gwm-")
    # Some procps releases lack pgrep --env. Scope by the exact private
    # XDG_RUNTIME_DIR, including for any daemon reparented on shutdown.
    result = subprocess.run(["pgrep", "-u", str(os.getuid()), "^at-spi"],
                            text=True, capture_output=True, timeout=3)
    assert result.returncode in (0, 1), result.stderr
    return {int(pid) for pid in result.stdout.split()} & runtime_processes(runtime)


def checkbox(tree):
    # GTK can briefly drop or rebuild a node while it changes state, so callers
    # that poll must treat a missing checkbox as "not yet" rather than failing.
    return next((node for node in tree["nodes"] if node["name"] == "Verify state" and node["role"] != "label"), None)


def exercise(client, report):
    initialize(client)
    tool = next(t for t in client.send("tools/list", {})["tools"] if t["name"] == "accessibility_tree")
    assert tool["annotations"]["readOnlyHint"] and not tool["annotations"]["openWorldHint"], tool
    client.call("accessibility_tree", error="start the private desktop")
    client.call("desktop_start")
    assert client.call("desktop_status")["accessibility"] == {"status": "ready"}
    assert client.call("accessibility_tree") == {"nodes": [], "skipped": 0, "truncated": False}
    client.call("launch_app")
    app = poll(lambda: snapshot(report), lambda state: state.get("ready"), "GTK window")
    runtime = Path(app["runtime"])
    environ = Path(f"/proc/{app['pid']}/environ").read_bytes().split(b"\0")
    assert any(value.startswith(os.fsencode(f"AT_SPI_BUS_ADDRESS=unix:path={runtime}/")) for value in environ)
    helpers = {Path(f"/proc/{pid}/exe").readlink().name: pid for pid in private_helpers(runtime)}
    assert helpers.keys() == {"at-spi-bus-launcher", "at-spi2-registryd"}, helpers
    daemon = child_executable(helpers["at-spi-bus-launcher"], "dbus-daemon")
    tracked = {*helpers.values(), daemon}

    frame = poll(lambda: client.call("screenshot"), lambda f: f["pixel"] == (38, 64, 90), "GTK pixels")
    tree = poll(lambda: client.call("accessibility_tree"),
                lambda t: any(n["name"] == "Fixture password" for n in t["nodes"]), "GTK registered")
    assert not tree["truncated"] and tree["skipped"] == 0
    for index, node in enumerate(tree["nodes"]):
        assert node.keys() == {"id", "parent", "depth", "role", "name", "states"}, node
        assert node["id"] == index
        if node["parent"] is None:
            assert index == node["depth"] == 0 and node["role"] == "application"
        else:
            assert node["parent"] < index and node["depth"] == tree["nodes"][node["parent"]]["depth"] + 1
    assert "checked" not in checkbox(tree)["states"]
    for args, reason in [({"max_depth": 0}, "max_depth"), ({"max_nodes": 1}, "max_nodes")]:
        cut = client.call("accessibility_tree", args)
        assert cut == {"nodes": tree["nodes"][:1], "truncated": True, "reason": reason, "skipped": 0}, cut

    # Reading the tree did not consume the frame used to target the text view.
    client.call("mouse_click", {"point": point(frame, 700, 150)})
    text = "Private 한글 🌱\n둘째 줄"
    client.call("type_text", {"text": text})

    def read_text():
        return client.call("accessibility_tree", {"include_text": True})

    tree = poll(read_text, lambda t: any(n.get("text") == text and "focused" in n["states"] for n in t["nodes"]),
                "exact multiline AT-SPI text")
    password = next(n for n in tree["nodes"] if n["name"] == "Fixture password")
    assert "text" not in password and "private-password-fixture" not in str(tree)
    assert not tree["truncated"] and tree["skipped"] == 0
    client.call("type_text", {"text": "한🌱" * 128})
    long_text = poll(read_text, lambda t: t.get("reason") == "max_text", "per-node text limit")
    editor = next(n for n in long_text["nodes"] if "focused" in n["states"])
    assert long_text["truncated"] and editor["text_truncated"] and editor["text"] == (text + "한🌱" * 128)[:256]

    client.call("mouse_click", {"point": point(client.call("screenshot"), 490, 260)})
    poll(lambda: client.call("accessibility_tree"), lambda t: "checked" in (checkbox(t) or {"states": []})["states"],
         "checked state")
    print(f"GTK: {len(tree['nodes'])} nodes, exact text {text!r}, password omitted, checkbox false -> true")

    registry = helpers["at-spi2-registryd"]
    with stopped_process(app["pid"]):
        slow = client.call("accessibility_tree")
        assert slow == {"nodes": [], "truncated": True, "skipped": 1, "reason": "node_timeout"}, slow
    with stopped_process(registry):
        start = time.monotonic()
        cut = client.call("accessibility_tree")
        assert cut == {"nodes": [], "truncated": True, "skipped": 0, "reason": "deadline"}, cut
        assert time.monotonic() - start < 3, "overall AT-SPI deadline"

    os.kill(registry, signal.SIGKILL)
    status = poll(lambda: client.call("desktop_status"), lambda s: s["accessibility"]["status"] == "unavailable",
                  "optional registry exit")
    assert "at-spi2-registryd" in status["accessibility"]["error"] and status["status"] == "application_running"
    assert status["capture"] == {"status": "ready"} and status["application"] == {"status": "running"}
    assert client.call("desktop_start")["status"] == "application_running"
    frame = client.call("screenshot")
    client.call("accessibility_tree", error="private accessibility unavailable")
    client.call("mouse_click", {"point": point(frame, 170, 135)})
    poll(lambda: snapshot(report), lambda s: s["pid"] == app["pid"] and s["clicks"] == 1, "same app after AT-SPI loss")

    assert client.call("desktop_stop")["status"] == "stopped"
    poll(lambda: [pid for pid in tracked if Path(f"/proc/{pid}").exists()], lambda pids: not pids, "AT-SPI reaped")
    assert not private_helpers(runtime) and not runtime.exists()
    print("Passed: deadline, optional service loss, preserved app/input/frame, 0/3 private AT-SPI processes left")


def main():
    with tempfile.TemporaryDirectory(prefix="gwm-accessibility-") as directory:
        report = Path(directory) / "gtk.json"
        fixture = Path(__file__).with_name("gtk_fixture.py").resolve()
        client = Client(Path(sys.argv[1]).resolve(), [sys.executable, fixture, report, "--accessibility"], sys.stderr)
        try:
            exercise(client, report)
        finally:
            client.close()


if __name__ == "__main__":
    main()
