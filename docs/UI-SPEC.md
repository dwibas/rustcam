# RustCam UI specification — single-row studio (bento) layout

Source of truth: `crates/rustcam/src/app.rs` (egui/eframe 0.38). Everything below
is what the shipped app actually renders. The screenshot is
[docs/app-screenshot.png](app-screenshot.png).

Default window **1240 x 760** client area, minimum **1040 x 620**.

---

## 1. Layout skeleton

```
┌──────────────────────────────────────────────────────────────────┐
│ Panel::top "top"  — toolbar, 1px bottom hairline                 │
├──────────────────────────────────────────────────────────────────┤
│                                                                  │
│   CentralPanel — hero preview (rounded stage, letterboxed video)  │
│                                                                  │
├──────────────────────────────────────────────────────────────────┤
│ Panel::bottom "error" — only while an error is < 15 s old         │
├──────────────────────────────────────────────────────────────────┤
│ Panel::bottom "dock" — 6 equal bento cards in ONE row (186 px)    │
└──────────────────────────────────────────────────────────────────┘
```

The error panel is declared **after** the dock so it stacks directly above it
(the first bottom panel sits on the bottom edge).

---

## 2. Palette

| Role | Hex |
| --- | --- |
| Canvas (central background / panel fill) | `#0B0C0F` |
| Toolbar & dock chrome | `#0E1014` |
| Bento card surface | `#13151A` |
| Card stroke (1px) / track | `#23262E` |
| Sunken inputs & dropdowns | `#0D0F13` |
| Button | `#1A1D24` |
| Button hovered | `#242832` |
| Button stroke | `#2C313D` |
| Primary `Stop` fill / dot & border | `#3A181E` / `#DC3545` |
| Primary `Connect` fill | `#10B981` |
| Emerald (live, installed, toggles on) | `#22C55E` |
| Mint (version badge) | `#34D399` |
| Cyan (gauge arc, decode bar) | `#38BDF8` |
| Purple (sparkline) | `#A78BFA` |
| Amber (connecting, warnings, transient) | `#F59E0B` |
| Red (error, retrying, battery low) | `#EF4444` |
| Preview stage / its border | `#090A0D` / `#22252A` |
| Error strip fill | `#261216` |
| Soft border (hairlines) | `#1F222A` |
| Text primary / secondary / tertiary | `#F3F4F6` / `#8B92A5` / `#5A6173` |
| Switch off | `#2A2E38` |

Radii: cards **10px**, buttons/inputs **6px**, pills **9px**, switch **9px**.
Typography: proportional for labels, **monospace for every numeric readout**;
card titles 12px semibold, helper text 10.5px, tiny text 9.5px.

---

## 3. Top toolbar

One horizontal row, 14px side padding, 9px vertical padding.

**Left:** `RustCam` (19px bold) + mint `v0.1.0` pill on the same line; directly
below, `Live Studio • DroidCam Client` in 11px muted text.

**Right** (right-to-left order, so visually left→right):
connection state word (`Idle` grey / `Connecting` amber / `Live` emerald /
`Retrying` red) · IP input (130px, hint `192.168.1.100`) · port input (52px,
monospace) · resolution dropdown (145px: `640 x 360`, `640 x 480 (4:3)`,
`960 x 540`, `1280 x 720 (HD)`, `1920 x 1080 (FHD)`) · `USB` button ·
primary action.

Primary action is a single button that swaps identity:
`● Stop` (fill `#3A181E`, border `#DC3545`, red dot painted at 15px from the
left, white bold text) while streaming, or solid emerald `Connect` when idle.

---

## 4. Hero preview

Rounded `#090A0D` stage with a 10px radius and `#22252A` border, 10px inner
padding, filling the whole area between toolbar and dock.

* **Streaming:** the texture is letterboxed (aspect preserved) and centred.
* **Idle:** `Not connected` (18px, muted) with
  `Enter your phone IP above, or plug in USB and press USB.` (12px, tertiary)
  directly beneath.
* **Starting:** `Waiting for video ...`.

While **live**, two overlays are painted over the video:

1. **Viewfinder brackets** — four white 40%-alpha `L` shapes, 22px arms, 1.5px
   stroke, inset 14px from the video rect corners.
2. **Top-left pill** — translucent `#0E1014` at ~78% alpha, `#2A2E38` border,
   11px radius, green dot + bold `Live` + `Streaming {w}×{h} over {USB|Wi-Fi}`.
3. **Bottom-left pill** — same chrome, `{w}×{h} @ {fps} fps` bold +
   `DirectShow VCam • {USB|Wi-Fi}` (the backend string is `v4l2 VCam` on Linux).

---

## 5. Bottom dock — six cards

`ui.columns(6)` with 8px gaps inside a 12px-padded `#0E1014` band, 1px top
hairline. Every card is `#13151A`, 1px `#23262E`, 10px radius, 10px inner
padding, minimum 122px content height.

### Card 1 — Framerate
* Header: `Framerate` + pill `Optimal` (emerald) while live, otherwise the
  connection state word in its state colour.
* Body: centred 58x58 **radial gauge** — 270° arc from 135° (gap at the bottom),
  5px stroke, `#23262E` track + cyan active arc, bold value centred with a small
  `fps` unit beneath. Full scale is 60 fps.
* Footer: `JPEG decode: X.XX ms` + 4px progress bar (cyan on `#23262E` track)
  representing the share of a 33.3 ms frame budget.

### Card 2 — Bitrate & Stream
* Header: `Bitrate & Stream` + pill `USB`/`Wi-Fi` (emerald) while live.
* Metric: `XX.XX` (20px bold) + `Mbps` muted.
* Body: 36px **sparkline** over the last 50 bitrate samples — purple 1.5px
  polyline with a 20%-alpha purple area fill, auto-scaled to the window peak
  (floor 0.5 Mbit/s).
* Footer: `Frame age: X.X ms`.

### Card 3 — Session
Four right-aligned monospace rows: `Frame #`, `Dropped`, `Uptime` (`-` when
idle), `Battery` (`-` when unavailable, e.g. over the iOS USB tunnel). When a
battery percentage exists, a 4px bar under the rows fills to that level
(red at ≤20%).

### Card 4 — Camera Controls
Entire body inside `add_enabled_ui(is_streaming)`, so it greys out when idle.
* Row 1: `Auto Focus` · `LED` · `Exp Lock` (toggle-styled: mint text + mint
  border when locked).
* Row 2: `Zoom` label · `-` button · 62px slider · `+` button · current level in
  monospace. The slider is an absolute target that is translated into the
  phone's relative `ZoomIn`/`ZoomOut` commands (max 2 steps per frame).
* Row 3: `White Balance` label + 96px dropdown (`Auto`, `Incandescent`,
  `Warm fluorescent`, `Twilight`, `Fluorescent`, `Daylight`, `Cloudy daylight`,
  `Shade`).

### Card 5 — Virtual Camera
* Header: `Virtual Camera` + pill `Installed` (emerald) or `None` (tertiary).
* Status line, 10.5px: `Publishing to RustCam Virtual Camera (Zoom/Teams/Chrome)`
  when live and publishing; `Stopped — start a stream to publish frames` when
  idle; `Disabled by --no-vcam (this run)` in amber for a `--no-vcam` run.
* Bottom-anchored secondary button: `Remove ›` / `Install ›`.
* Transient (12 s) message in amber above the button after install/remove.

### Card 6 — Quick Settings
* Row: `Publish` + pill switch (drives "publish frames while streaming";
  tooltip carries the long description).
* Row: `Minimize to tray` + pill switch (drives `close_to_tray`; disabled if no
  tray icon could be created).
* Row: `Mirror` and `Flip` checkboxes.
* Bottom-anchored full-width `Hide to Tray` button.

---

## 6. Error strip

Rendered only while `error` is younger than 15 s: full-width `#261216` band,
7px vertical padding, `⚠ <message>` in `#EF4444` at 11.5px, positioned directly
above the dock.

---

## 7. Custom painter widgets

| Widget | Contract |
| --- | --- |
| `radial_gauge(ui, value, max, label, unit, color) -> Response` | 58x58, 270° arc from 135°, 56 segments, 5px stroke, value centred at 17px + unit at 9px; hover tooltip shows `label: value unit`. |
| `sparkline_chart(ui, &[f32], stroke_color)` | 36px tall, area fill built from per-sample columns at 20% alpha plus a 1.5px polyline; needs ≥2 samples. |
| `pill_toggle(ui, &mut bool) -> Response` | 32x17 track (`#22C55E` on / `#2A2E38` off, 9px radius) + 6.5px white knob; clicking flips the value and marks the response changed. |
| `status_pill(ui, text, color)` | Rounded badge: 15%-alpha tint fill, 38%-alpha border, 2.5px dot, 9.5px coloured text. |
| `bento_card(ui, add)` | Card chrome wrapper (fill/stroke/radius/margins/min height). |
| `card_header(ui, title, right)` | Title (truncating) on the left, badge pushed right. |
| `progress_bar(ui, frac, color)` | 4px rounded track + fill. |
| `paint_viewfinder(painter, rect)` | Four `L` corner brackets. |
| `overlay_pill(ctx, id, pos, dot, bold, rest)` | Floating translucent pill via `egui::Area` (Foreground order, non-interactive). |
| `kv_row(ui, key, value)` / `hairline(ui, color)` / `tint(color, alpha)` | Small helpers. |

---

## 8. Tray (outside the window)

32x32 icon: blue rounded tile, white lens ring with a dark centre, red record dot.
Tooltip: `RustCam`, or `RustCam - connecting` / `- streaming WxH` /
`- reconnecting`. Menu: `Show RustCam`, `Close button minimizes to tray`
(checkable), `Quit`.

---

## 9. States at a glance

| State | Toolbar | Preview | Pills |
| --- | --- | --- | --- |
| Idle | `Idle` grey, emerald `Connect` | `Not connected` + hint | grey `Idle` |
| Connecting | `Connecting` amber | `Waiting for video ...` | amber `Connecting` |
| Live | `Live` emerald, red `● Stop` | video + brackets + 2 pills | emerald `Optimal` / `USB` |
| Retrying | `Retrying` red | last frame or `Waiting ...` | red `Retrying` |
| Error (<15 s) | unchanged | unchanged | red strip above dock |

---

## 10. Prompt notes (if regenerating the mockup)

* Say "desktop application, 1240x760, 1x scale, no device frame".
* The dock is exactly **six equally wide cards in one row** — not a grid, not
  scrollable.
* Only the badges, gauge arc, sparkline and error strip carry colour; everything
  else is greyscale text on obsidian.
* No icons anywhere in the cards; the only glyphs are `●` (live dot), `⚠`, `›`,
  and the `-`/`+` buttons.
