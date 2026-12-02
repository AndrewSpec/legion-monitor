# Offline monitor mocks

The Overview monitor graphic depends on data that normally comes from the
physical monitor. These scripts replace `ddcutil` and `kscreen-doctor` with
canned answers so the GUI can be built, rendered and reviewed without hardware.
The canned monitor also reports a representative picture/color feature set
(brightness, contrast, gamma, sharpness, temperature, preset and RGB gains), the
Lenovo vendor picture controls, and the F8/F7 feature registers used by the
Inputs and Multi-view pages.

These are test values, not measurements; a mock run does not prove hardware
support. Without `LEGION_MOCK_STATE_DIR`, reads are static and writes are no-ops.
With it set to an existing private writable directory, `ddcutil` persists
indexed features and multi-view writes across invocations. The selected
scenario supplies defaults for files not yet written. Use a fresh directory
for each independent run or scenario; changing the scenario does not clear
persisted values. Unsupported writes, such as picture controls or the `0xA4`
PiP mask, remain no-ops.

## Scenarios

| `LEGION_MOCK_SCENARIO` | Panel | State |
|---|---|---|
| `single-16:9` | 1920 × 1080, unknown model (desktop fallback) | single input |
| `single-21:9` | Legion R34w-30, 3440 × 1440 | single input |
| `single-32:9` | Legion R45w-30, 5120 × 1440 | single input |
| `pbp-32:9` | Legion R45w-30, 5120 × 1440 | PBP 50/50, USB-C left, HDMI 1 right |
| `pbp-32:9-75` | Legion R45w-30, 5120 × 1440 | PBP with an unexpected 75/25 layout (`0xF5=0x0401`); the app repairs it to 50/50 |
| `pip-21:9` | Legion R34w-30, 3440 × 1440 | PiP, DisplayPort main, HDMI 2 inset |
| `true-split-32:9` | Legion R45w-30, 5120 × 1440 | Hardware True Split 50/50 over USB-C (`0xF4=0x0200`, `0xF7=1`, two external screens) |
| `true-split-stale` | Legion R45w-30, 5120 × 1440 | True Split after the OSD: USB-C in `0x60`, stale `0xF5=0x0402` |

## Rendering a page

```bash
cargo build
tools/mock/render.sh single-32:9
tools/mock/render.sh pbp-32:9 gui-pbp.png
tools/mock/render.sh pbp-32:9 gui-multiview.png multi-view 1180x1370
```

`render.sh` starts Xvfb, puts `tools/mock` first on `PATH`, resizes the window
to 1180 × 1200 (or the optional fourth argument, `WIDTHxHEIGHT`) and captures
it with ImageMagick. The optional third argument is the page passed to
`--page` (default `overview`). Override the connector with
`LEGION_MOCK_CONNECTOR` if a test needs an HDMI link.

For the English documentation screenshots, point `XDG_CONFIG_HOME` at a
temporary directory with `{"language":"en"}` in
`legion-monitor/settings.json`.

## Running the application interactively against a mock

```bash
PATH="$PWD/tools/mock:$PATH" LEGION_MOCK_SCENARIO=pbp-32:9 \
    ./target/debug/legion-monitor --page overview
```

On a Wayland desktop, force the X11 backend for an Xvfb run
(`unset WAYLAND_DISPLAY; export WINIT_UNIX_BACKEND=x11`) and use software GL.

## Stateful DDC checks

| State file | Contents |
|---|---|
| `f8` | F8 feature index |
| `f7-000b`, `f7-000d`, `f7-0015` | F7 values for DP version, USB speed, and True Split, respectively |
| `a5` | Internal window selector; `getvcp a5` still returns `0` |
| `f2`, `f4`, `f5` | Swap command, effective multi-view mode, and PBP layout, respectively |
| `60`, `f0` | Input source and window-pair readback; packed pairs store the secondary source in the high byte |
| `95`, `96`, `97`, `98` | PiP rectangle edges (left, top, right, bottom) in decimal pixels |

A nonzero F7 at index `0x0015` starts True Split: F4 reports `0x0200`,
F5 defaults to `0x0101`, and F0 mirrors the primary input into both bytes.
Clearing that feature leaves F5 unchanged until explicitly cleared. For ordinary
PBP, write `A5=0x0200`, optionally set F5, then write the packed pair to 60.
For PiP, write the four rectangle edges and `A5=0x0100`; the packed 60 write
activates PiP. The single-picture sequence clears the indexed True Split feature,
F5, F2, and A5 before writing a single source to 60; F4 then reads `0000` and
F0 reads `FFFF`.

Example from the repository root (uses only the mock executable):

```sh
export LEGION_MOCK_SCENARIO=single-32:9
export LEGION_MOCK_STATE_DIR="$(mktemp -d)"
tools/mock/ddcutil --display 1 --noverify setvcp F8 0x0015
tools/mock/ddcutil --display 1 --noverify setvcp F7 0x01
tools/mock/ddcutil --display 1 --terse getvcp F7 F4 F5 60 F0
```

This models DDC readback, not physical link timing or hardware failures.
