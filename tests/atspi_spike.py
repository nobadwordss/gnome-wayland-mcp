"""Probe private AT-SPI over the wire. --compare-host is read-only and opt-in."""

import argparse
from collections import deque
from contextlib import contextmanager
from dataclasses import dataclass
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile

import gi
gi.require_version("Atspi", "2.0")
from gi.repository import Atspi, Gio, GLib
from PIL import Image, ImageChops

from headless_smoke import Client, child_executable, children, initialize, point, poll, snapshot

DBUS = ("org.freedesktop.DBus", "/org/freedesktop/DBus")
LAUNCHER = ("org.a11y.Bus", "/org/a11y/bus")
ROOT = ("org.a11y.atspi.Registry", "/org/a11y/atspi/accessible/root")
ACCESSIBLE = "org.a11y.atspi.Accessible"
TEXT = "org.a11y.atspi.Text"
COMPONENT = "org.a11y.atspi.Component"
BODY = "Private 한글 🌱\ncafé"


def connect(address):
    flags = Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION | Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT
    return Gio.DBusConnection.new_for_address_sync(address, flags, None, None)


def call(bus, ref, interface, method, signature=None, *args):
    params = GLib.Variant(signature, args) if signature else None
    return bus.call_sync(*ref, interface, method, params, None,
                         Gio.DBusCallFlags.NO_AUTO_START, 1000, None).unpack()[0]


def prop(bus, ref, interface, name):
    return call(bus, ref, "org.freedesktop.DBus.Properties", "Get", "(ss)", interface, name)


@dataclass
class Node:
    ref: tuple
    depth: int
    role: str
    name: str


def walk(bus):
    queue = deque((ref, 0) for ref in call(bus, ROOT, ACCESSIBLE, "GetChildren"))
    seen = set()
    while queue and len(seen) < 512:
        ref, depth = queue.popleft()
        if ref in seen:
            continue
        seen.add(ref)
        try:
            role = Atspi.Role(call(bus, ref, ACCESSIBLE, "GetRole"))
            yield Node(ref, depth, role.value_nick, prop(bus, ref, ACCESSIBLE, "Name"))
            if depth < 32:
                queue.extend((child, depth + 1) for child in call(bus, ref, ACCESSIBLE, "GetChildren"))
        except GLib.Error as error:
            if Gio.DBusError.get_remote_error(error) not in {
                "org.freedesktop.DBus.Error.UnknownObject", "org.freedesktop.DBus.Error.UnknownMethod",
            }:
                raise


def find_node(bus, predicate):
    return poll(lambda: next((node for node in walk(bus) if predicate(node)), None), bool, "AT-SPI node")


def states(bus, node):
    words = call(bus, node.ref, ACCESSIBLE, "GetState")
    return {value.value_nick for i, value in Atspi.StateType.__enum_values__.items()
            if i // 32 < len(words) and words[i // 32] & (1 << (i % 32))}


def contents(bus, node):
    assert TEXT in call(bus, node.ref, ACCESSIBLE, "GetInterfaces")
    count = prop(bus, node.ref, TEXT, "CharacterCount")
    return call(bus, node.ref, TEXT, "GetText", "(ii)", 0, min(count, 128))


def extents(bus, node, coord_type):
    return call(bus, node.ref, COMPONENT, "GetExtents", "(u)", coord_type)


def owner_pid(bus, name):
    return call(bus, DBUS, DBUS[0], "GetConnectionUnixProcessID", "(s)", name)


def registry_pids(bus):
    return {owner_pid(bus, name) for name, _ in call(bus, ROOT, ACCESSIBLE, "GetChildren")}


def compare_host(session, accessibility, fixture_pid):
    # No AT-SPI initialization, registration, activation, or host widget traversal.
    host = connect(os.environ["DBUS_SESSION_BUS_ADDRESS"])
    # GetAddress itself can start a bus lazily, even on a NO_AUTO_START call.
    # Only ask an existing launcher with an already-running bus backend.
    assert pgrep(owner_pid(host, LAUNCHER[0]), "^dbus-"), "host AT-SPI bus is not running"
    host_a11y = connect(call(host, LAUNCHER, LAUNCHER[0], "GetAddress"))
    for private, real in [(session, host), (accessibility, host_a11y)]:
        assert call(private, DBUS, DBUS[0], "GetId") != call(real, DBUS, DBUS[0], "GetId")
    private_pids = registry_pids(accessibility)
    real_pids = registry_pids(host_a11y)
    assert private_pids == {fixture_pid} and private_pids.isdisjoint(real_pids)
    print(f"Distinct bus IDs; host app PIDs: {len(real_pids)}, private: 1, overlap: 0")
    host_a11y.close_sync(None)
    host.close_sync(None)


def pgrep(parent, pattern):
    result = subprocess.run(["pgrep", "-P", str(parent), pattern], capture_output=True, text=True)
    assert result.returncode in (0, 1), result.stderr
    return {int(pid) for pid in result.stdout.split()}


@contextmanager
def desktop(binary, app, *, missing=False, terminate=False):
    client = Client(binary, app, sys.stderr)
    try:
        initialize(client)
        assert client.call("desktop_start")["status"] == "desktop_running"
        (worker,) = children(client.process.pid)
        mutter = child_executable(worker, "mutter")
        env = Path(f"/proc/{mutter}/environ").read_bytes().split(b"\0")
        root = Path(next(os.fsdecode(v).split("=", 1)[1] for v in env if v.startswith(b"XDG_RUNTIME_DIR=")))
        assert root.parent == Path("/tmp") and root.name.startswith("gwm-")
        session = connect(f"unix:path={root}/bus")
        owned = pgrep(worker, "^at-spi")
        bus = None
        if missing:
            assert not owned and not call(session, DBUS, DBUS[0], "NameHasOwner", "(s)", LAUNCHER[0])
        else:
            address = call(session, LAUNCHER, LAUNCHER[0], "GetAddress")
            assert address.startswith(f"unix:path={root}/")
            bus = connect(address)
            launcher = owner_pid(session, LAUNCHER[0])
            assert not registry_pids(bus) and owned == {launcher, owner_pid(bus, ROOT[0])}
            (daemon,) = pgrep(launcher, "^dbus-daemon$")
            owned.add(daemon)
        assert client.call("launch_app")["status"] == "application_running"
        yield client, session, bus
        if terminate:
            client.process.send_signal(signal.SIGTERM)
            assert client.process.wait(timeout=10) == 0
        else:
            assert client.call("desktop_stop")["status"] == "stopped"
        poll(lambda: [pid for pid in owned if Path(f"/proc/{pid}").exists()], lambda p: not p, "AT-SPI reaped")
        assert not pgrep(worker, "^at-spi") and not root.exists()
        if bus is not None and not bus.is_closed():
            bus.close_sync(None)
        if not session.is_closed():
            session.close_sync(None)
        print(f"{'SIGTERM' if terminate else 'desktop_stop'}: 0/{len(owned)} tracked AT-SPI PIDs remain")
    finally:
        client.close()


def smoke_fixture(binary, directory, check_host, missing):
    report = directory / "gtk.json"
    app = [sys.executable, Path(__file__).with_name("gtk_fixture.py").resolve(), report]
    with desktop(binary, app, missing=missing) as (client, session, bus):
        mapped = poll(lambda: snapshot(report), lambda s: s.get("ready"), "GTK window")
        frame = poll(lambda: client.call("screenshot"), lambda f: f["pixel"] == (38, 64, 90), "GTK pixels")
        if bus:
            button = find_node(bus, lambda n: n.name == "Click target" and n.role != "label")
            print(f"Fixture: {button.role} {button.name!r}; window={extents(bus, button, 1)}")
            if check_host:
                compare_host(session, bus, mapped["pid"])
        client.call("mouse_click", {"point": point(frame, 700, 150)})
        client.call("type_text", {"text": BODY})
        if bus:
            verify_text(bus, "GTK fixture")
        else:
            poll(lambda: snapshot(report), lambda s: s["text"] == BODY, "GTK input without AT-SPI")


def verify_text(bus, app):
    node = find_node(bus, lambda n: n.role == "text" and "editable" in states(bus, n))
    poll(lambda: contents(bus, node), lambda text: text == BODY, "AT-SPI text round-trip")
    assert {"focused", "editable"} <= states(bus, node)
    print(f"{app}: {node.role} at depth {node.depth} (app=0), focused+editable, Text.GetText={BODY!r}")


def marker_pixels(image):
    delta = ImageChops.difference(image, Image.new("RGB", image.size, "#d84292"))
    r, g, b = delta.split()
    mask = ImageChops.lighter(ImageChops.lighter(r, g), b).point(lambda d: 255 if d <= 10 else 0)
    return {"marker": mask.getbbox()}


def geometry(binary, mode):
    app = [sys.executable, Path(__file__).with_name("atspi_geometry_fixture.py").resolve(), mode]
    with desktop(binary, app, terminate=(mode == "maximized")) as (client, _, bus):
        marker = find_node(bus, lambda n: n.name == "Pixel marker" and n.role != "label")
        checkbox = find_node(bus, lambda n: n.name == "Check state" and n.role != "label")

        def measure(old_box=None):
            previous = None
            x, y, w, h = extents(bus, marker, Atspi.CoordType.WINDOW)

            def settled(frame):
                nonlocal previous
                box = frame["marker"]
                repeated = box == previous
                previous = box
                return (box and box != old_box and repeated
                        and (box[2] - box[0], box[3] - box[1]) == (w, h))

            # Discard mapping/drag animation frames before comparing geometry.
            frame = poll(lambda: client.call("screenshot", inspect_frame=marker_pixels), settled, "settled marker")
            left, top, right, bottom = frame["marker"]
            screen = extents(bus, marker, Atspi.CoordType.SCREEN)
            pixels = (left, top, right - left, bottom - top)
            print(f"{mode}: SCREEN={screen}, WINDOW={(x, y, w, h)}, PNG={pixels}")
            return frame, (left - x, top - y)

        frame, origin = measure()
        x, y, w, h = extents(bus, checkbox, Atspi.CoordType.WINDOW)
        assert "checked" not in states(bus, checkbox)
        client.call("mouse_click", {"point": point(frame, origin[0] + x + w // 2, origin[1] + y + h // 2)})
        poll(lambda: states(bus, checkbox), lambda s: "checked" in s, "checked state after click")
        print(f"{checkbox.role} {checkbox.name!r}: checked false -> true")
        if mode == "windowed":
            frame = client.call("screenshot", inspect_frame=marker_pixels)
            left, top, _, _ = frame["marker"]
            # The fixture puts its marker 70 px below the content/titlebar boundary.
            x, y = left + 105, top - 90
            client.call("mouse_drag", {"frame_id": frame["frame_id"], "start": {"x": x, "y": y},
                                       "end": {"x": x + 100, "y": y + 55}})
            _, after = measure(frame["marker"])
            assert after != origin, "titlebar drag did not move the window"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("server", type=Path)
    parser.add_argument("--compare-host", action="store_true", help="requires an already running host registry")
    parser.add_argument("--missing", action="store_true", help="expect absent AT-SPI helpers (mask externally)")
    args = parser.parse_args()
    binary = args.server.resolve()
    with tempfile.TemporaryDirectory(prefix="atspi-spike-") as directory:
        smoke_fixture(binary, Path(directory), args.compare_host, args.missing)
    if not args.missing:
        for mode in ("maximized", "windowed"):
            geometry(binary, mode)
        if Path("/usr/bin/gnome-text-editor").is_file():
            with desktop(binary, ["/usr/bin/gnome-text-editor", "--new-window"], terminate=True) as (client, _, bus):
                find_node(bus, lambda n: n.role == "text" and "focused" in states(bus, n))
                client.call("type_text", {"text": BODY})
                verify_text(bus, "GNOME Text Editor")


if __name__ == "__main__":
    main()
