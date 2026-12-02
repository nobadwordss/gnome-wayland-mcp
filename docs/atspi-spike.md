# Private AT-SPI feasibility spike

**Go for a read-only semantic tree; do not use its rectangles as monitor pixel targets.**
Fedora 45, Mutter 51.1, GTK 4.24.2, at-spi2-core 2.62.2, GNOME Text Editor 51.0;
one 960×540 monitor at scale 1. This branch prototypes service ownership and a wire
probe. It does not add an MCP tool.

## What ran

`Runtime::start` starts `/usr/libexec/at-spi-bus-launcher --launch-immediately` on the
existing private session bus, before Mutter starts. `ATSPI_DBUS_IMPLEMENTATION=dbus-daemon`
selects a foreground bus child instead of Fedora's systemd-oriented broker backend.
`org.a11y.Bus.GetAddress` returned `unix:path=/tmp/gwm-…/at-spi/bus,guid=…`. The
prototype accepts only a filesystem socket under that runtime, starts `at-spi2-registryd`
with that address, and checks both well-known names against the PIDs it spawned. GTK
discovered the bus normally; it did not need an address override or `GTK_A11Y=atspi`.
No systemd service or standard session service directory was added.

* **Isolation:** the host and private *session* bus IDs differed; their *accessibility*
  bus IDs also differed. Before `launch_app`, the private registry had zero roots.
  With the fixture mapped, its only application PID was the fixture's. The already
  running host registry had five application PIDs, with no overlap. The optional
  host check reads address/owner metadata, bus IDs and registry root references;
  it does not register an AT or inspect host widgets. This is isolation of service
  discovery, not a security sandbox against programs running under the same UID.
* **GTK:** the smoke fixture exposed application → frame `Private MCP smoke test` →
  panel → button `Click target` / multiline `text`. After an MCP click and `type_text`,
  `GetState` included `focused` and `editable`, and `Text.GetText` returned
  `Private 한글 🌱\ncafé` with an actual newline. The unmodified GNOME Text Editor
  returned the identical string from its focused GtkSourceView at **depth 23**
  (application = 0). The geometry fixture's `check-box` changed from unchecked to
  checked after an MCP click. The smoke-fixture JSON provided readiness and its PID;
  the text comparisons with AT-SPI enabled did not read text from the report.
* **`GTK_A11Y=none`:** at `4bb51f5`, the private session config has no a11y service
  to activate. With GTK defaults the fixture still mapped, but GTK logged
  `ServiceUnknown: The name org.a11y.Bus was not provided by any .service files`,
  explicitly recommending `GTK_A11Y=none`. With `none` it mapped without that
  warning; even with the new bus running it registered **zero** roots. The pointer
  gesture test also passed with the override removed on the spike. This explains
  the effect of the existing test setting; its introducing commit gives no further rationale.
* **Electron/Chromium:** proposed command is `electron --ozone-platform=wayland
  --force-renderer-accessibility …`. The first flag is already in `tests/electron_smoke.py`;
  the second forces the renderer AX tree ([Chromium switch handling](https://github.com/chromium/chromium/blob/main/content/browser/accessibility/browser_accessibility_state_impl.cc)).
  No installed Electron/Chromium executable was available for this run. The existing
  smoke test checks rendering and input, not native AT-SPI exposure.

## Screen vs. window coordinates

A GTK button has a solid distinctive fill. `tests/atspi_spike.py` measures its
settled PNG bounding box, independently of AT-SPI and of where the compositor
placed the window. All values below are `(x, y, width, height)`.

| Single window | `Component.GetExtents(SCREEN=0)` | `GetExtents(WINDOW=1)` | Actual monitor PNG |
|---|---|---|---|
| Maximized with header bar | (0,0,160,50) | (60,117,160,50) | (60,117,160,50) |
| Windowed initially | (0,0,160,50) | (60,117,160,50) | (365,265,160,50) |
| Same window after titlebar drag | (0,0,160,50) | (60,117,160,50) | (465,320,160,50) |

The initial window origin (305,148) matches centering the 350×245 window; after the
drag it was (405,203). The frame itself reported (0,0,350,245) in both coordinate
spaces. On the fullscreen GTK smoke fixture the text view similarly reported
SCREEN (0,0,400,100), WINDOW (450,110,400,100). Plain Mutter had no
`org.gnome.Shell.Introspect` owner. Its DisplayConfig/monitor stream described the
monitor; no enumerated public interface supplied a per-window monitor origin.
`org.freedesktop.a11y.PointerLocator.QueryPointer` returned `AccessDenied` to an
ordinary private session client and its advertised coordinates are relative.
Window coordinates matched pixels in the controlled maximized case, not generally.

## Startup, shutdown and failures

* Warm debug builds, 12 alternating paired `desktop_start`/`desktop_stop` runs after
  one discarded warm-up pair. Session-bus ready → both AT-SPI names owned: **10–11 ms**.
  End-to-end start medians: 1244.8 ms baseline, 1239.8 ms spike; median paired
  difference +3.9 ms (range −48.0 to +73.3 ms). The desktop/capture startup variation
  was larger than the service cost.
* `pgrep` identified the managed launcher, its `dbus-daemon` child and the managed
  registry. All three original PIDs and the runtime directory disappeared on both
  `desktop_stop` and server SIGTERM. Only the two original host AT-SPI processes
  matched the final user-wide `pgrep` for `^at-spi`.
* With both helpers hidden in a mount namespace, `desktop_start`, GTK launch, PNG
  capture and text insertion still succeeded. The same check passed with only the
  registry replaced by `/usr/bin/false`, and with a stalled registry (1 s timeout).
  Partial startup tears down the optional group. An additional registry-loss test
  found the stock accessibility bus can auto-activate a replacement after a crash;
  it also exited at stop. A production reader should detect an owner change and
  invalidate old references.

## Phase 2: `accessibility_tree` in Rust

Use the existing `zbus`, private connections and MCP read-only annotation. Keep the
capability optional with an unavailable reason. Start the helpers before the app,
bind the reader to this desktop lifetime, and cancel reads on stop. Start at
`org.a11y.atspi.Registry:/org/a11y/atspi/accessible/root` and walk iteratively:

1. `Accessible.GetChildren` returns `a(so)` (bus name, object path). Track visited
   pairs; prefer `ChildCount` + bounded `GetChildAtIndex` on very wide nodes.
2. Read `Accessible.Name` via Properties, `GetRole` (`u`), `GetState` (`au`, 32-bit
   words), and `GetInterfaces`. If text is requested and supported, read
   `Text.CharacterCount` and `Text.GetText(0,min(count,256))` using character offsets.
   Skip password fields. Treat vanished widgets as partial results.
3. Suggested budgets: depth 32, 256 nodes (hard cap 512), 64 KiB of serialized
   JSON, 200 ms per call and 2 s per walk. Return `truncated` / reason on limits.
   Local node/parent indices last only for that response. Optional WINDOW bounds
   must be labeled; they do not issue a pointer target or a `frame_id`.

Example node: `{"parent":3,"role":"text","name":"","states":["editable","focused"],"text":"…","bounds":{"space":"window","x":450,"y":110,"width":400,"height":100}}`
in `{"nodes":[...],"truncated":false}`. Estimate **280–400 Rust LOC** total for
optional lifecycle, walker, limits and MCP wiring, plus smoke coverage. No new Rust
crate needed. Ubuntu CI: add `at-spi2-core`, `gir1.2-atspi-2.0` and `procps` to the
existing dbus-daemon / GTK4 / Python GI / Pillow dependencies. `gnome-text-editor`
is optional. Ubuntu and Chromium coverage remain to be verified.

```sh
cargo build --locked
/usr/bin/python3 -B tests/atspi_spike.py target/debug/gnome-wayland-mcp
# Only on a machine with an already running host AT-SPI registry:
/usr/bin/python3 -B tests/atspi_spike.py target/debug/gnome-wayland-mcp --compare-host
# Fedora missing-helper check, without changing the installed packages:
bwrap --ro-bind / / --dev-bind /dev /dev --bind /tmp /tmp --tmpfs /usr/libexec -- \
  /usr/bin/python3 -B tests/atspi_spike.py target/debug/gnome-wayland-mcp --missing
```
