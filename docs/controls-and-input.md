# Controls, Mouse & Keyboard, DualSense & Trainer Guide

---

## 1. Mouse & Keyboard (`XIAOHU_CONTROLS=auto|mnk|pad`)

Stock `xiaohu` only supported keyboard-as-gamepad buttons with no mouse input. Our **Enhanced Fork (v2+)** adds Raw Input (`WM_INPUT`) mouse camera look, mouse triggers, scroll-wheel cycling, PC keyboard key-cap prompts, and customizable `controls.ini` keybinds.

### Capturing & Releasing the Mouse
- **Capture mouse:** Wait for startup shader compilation to finish, then **left-click inside the game window** (when no controller is active, or anytime when `XIAOHU_CONTROLS=mnk`).
- **Release mouse:** Press **`F10`** (opens the settings overlay) or **`Alt+Tab`** out of the window.

### Default PC Keyboard & Mouse Bindings

| Action | Default Key / Mouse Button | Xbox Equivalent |
|---|---|---|
| **Move / Steer** | `W` `A` `S` `D` | Left Stick |
| **Camera Look / Aim** | **Mouse Movement** *(or `I` `J` `K` `L`)* | Right Stick |
| **Shoot / Accelerate (Gas)** | **Left Mouse Button** *(or `X`)* | Right Trigger (`RT`) |
| **Aim / Brake / Reverse** | **Right Mouse Button** *(or `Z`)* | Left Trigger (`LT`) |
| **Sprint** | `Left Shift` | `A` |
| **Confirm / Accept** | `Enter` | `A` |
| **Jump / Handbrake** | `Space` | `X` |
| **Reload / Cancel / Back** | `R` / `Backspace` | `B` |
| **Enter / Exit Vehicle** | `F` | `Y` |
| **Interact / Context** | `E` | D-Pad Right |
| **Weapon Wheel** | `Tab` / **Mouse Side Button 4** | Left Bumper (`LB`) |
| **Take Cover** | `Q` / **Mouse Side Button 5** | Right Bumper (`RB`) |
| **Cycle Weapons / D-Pad Left-Right** | **Mouse Scroll Wheel** | D-Pad Left / Right |
| **Crouch / Stealth** | `Left Ctrl` | Left Stick Click (`L3`) |
| **Look Behind** | `C` / **Middle Mouse Click** | Right Stick Click (`R3`) |
| **Phone / D-Pad** | `1` `2` `3` `4` *(or Arrow Keys)* | D-Pad Up / Down / Left / Right |
| **Camera Mode / View** | `V` | View / Select |
| **Pause / Map** | `Esc` / `P` / `M` | Menu / Start |
| **Xiaohu Settings Menu** | **`F10`** | — |
| **Xiaohu Performance Overlay** | **`F9`** | — |
| **Borderless Window Toggle** | **`Alt + Enter`** | — |

### Controls profiles
`F1` / `F10` → Controls starts with a **Controls profile** row. You can also pick the startup preset in the Xiaohu Launcher (**Settings → Controls / Input → M&K controls preset**) or pass `XIAOHU_MNK_PRESET=default|suggested|classic`.

- **Modern PC (default)**: the built-in layout above (the ini names follow Xbox buttons: `sprint` is A, `jump` is X, `crouch` is L3). Nothing changes unless you pick another preset.
- **Suggested**: an alternative layout many players prefer, with explicit key/mouse bindings (no hidden secondary `1`–`4` or side-button binds on foot), keyboard driving (`W`/`S` gas/brake, `LMB`/`RMB` vehicle fire/aim) enabled by default, vehicle camera auto-center off (free camera), a persistent virtual cursor on the weapon/radio radial wheel (scroll wheel cycles `LT`/`RT` variants inside the wheel), Smooth EMA stick-look fallback (`0.06` sensitivity, `0.25` dead-zone floor, `0.40` EMA smoothing), and half-speed (`0.50x`) `WASD` movement on the map and menus. Every behaviour setting remains individually adjustable in `F1` → Controls or `controls.ini`.
- **Classic PC**: maps traditional PC action-game keys onto the title's Default pad scheme so the in-game *effects* match: `Shift` runs (L3, not A), `Space` jumps (A, not X), `Ctrl` crouches (B, not L3), `F`/`E` interact or enter (Y), `Q` takes cover (RB), `Tab` is the loadout (LB), `C` looks behind (R3), `Caps Lock` is Focus, `Mouse3`/`B` melee (X), `V`/`M` the map (View), `T` the phone, and — in a vehicle — `G` horn (L3), `Q` radio / vehicle menu (D-pad Left), `H` headlights (B), `Space` handbrake (A); in an aircraft's pilot seat the flight keys (below); `Mouse4` / `Mouse5` held for the puzzle drag (below). A `profile = classic` file written before those keys existed stays Classic PC and takes them at the next start.
- **Custom**: any binding or behaviour edit you make in `F1` → Controls is saved as **Custom** and never overwritten silently. Switching away from Custom backs up your custom file to `controls.custom.bak.ini` in the same settings folder, and switching back to Custom restores it.

### Suggested layout

| Context | Action | Suggested Key / Mouse | Xbox Equivalent |
|---|---|---|---|
| **On foot** | Move | `W` `A` `S` `D` | Left Stick |
| **On foot** | Camera Look / Aim | **Mouse (1:1)** *(or `I` `J` `K` `L`)* | Right Stick |
| **On foot** | Shoot / Fire | **Left Mouse Button** *(or `C`)* | Right Trigger (`RT`) |
| **On foot** | Aim | **Right Mouse Button** *(or `Z`)* | Left Trigger (`LT`) |
| **On foot** | Sprint / Confirm | `Shift` / `Enter` | `A` |
| **On foot** | Jump / Melee | `Space` | `X` |
| **On foot** | Reload / Cancel / Back | `R` / `Backspace` | `B` |
| **On foot** | Enter / Exit Vehicle | `F` | `Y` |
| **On foot** | Weapon Wheel | `Tab` | Left Bumper (`LB`) |
| **On foot** | Take Cover | `Q` | Right Bumper (`RB`) |
| **On foot** | Crouch / Stealth | `Ctrl` | Left Stick Click (`L3`) |
| **On foot** | Look Behind | **Middle Mouse (`Mouse3`)** | Right Stick Click (`R3`) |
| **On foot** | Pause / Menu | `Esc` | Menu / Start |
| **On foot** | Camera Mode / View | `V` | View / Select |
| **On foot** | Phone / D-Pad | `Up` `Down` `Left` `Right` | D-Pad |
| **Driver seat** *(car/bike/boat)* | Gas / Brake / Steer | `W` / `S` / `A` `D` | `RT` / `LT` / Left Stick X |
| **Driver seat** | Lean Forward / Back | `Shift` / `Ctrl` | Left Stick Y |
| **Driver seat** | Aim / Fire from Vehicle | **Right Mouse (`LB`)** / **Left Mouse (`RB`)** | `LB` / `RB` |
| **Driver seat** | Look Behind | **Middle Mouse (`Mouse3`)** | `R3` |
| **Driver seat** | Vehicle Camera | Free camera (auto-center off; `F8` cycles) | — |
| **Aircraft pilot** | Pitch / Roll / Throttle | `W` `A` `S` `D` / **LMB** (`RT`) / **RMB** (`LT`) | Left Stick / `RT` / `LT` |
| **Radial wheel** | Select Sector / Cycle Variants | Persistent mouse cursor / **Scroll Wheel** (`LT`/`RT`) | Right Stick / `LT`/`RT` |
| **World map** | Pan / Zoom / Waypoint / WASD | Drag / Scroll / Click / `WASD` at `0.50x` speed | Left Stick / Triggers / `A` |

To switch to **Suggested**:
- **In-game:** Press **`F1`** → **Controls** → set **Controls profile** to **Suggested** (applies live; keyboard driving activates on next start if it was off).
- **Launcher:** Open **Settings** → **CONTROLS / INPUT** → set **M&K controls preset** to **Suggested**.
- **Environment variable:** Set `XIAOHU_MNK_PRESET=suggested` (or `default` to force Default without modifying `controls.ini`).

### Optional Vehicle Controls (off by default)
- **Keyboard driving** (`keyboard_driving = 1` in `controls.ini`, or `XIAOHU_KEYBOARD_DRIVING=1`): in the driver's seat (not aircraft), `W` / `S` are gas / brake, `Shift` / `Ctrl` lean, and the right / left mouse buttons are `LB` / `RB`.
- **No vehicle camera auto-center** (`vehicle_auto_center = 0`, or `XIAOHU_VEHICLE_AUTO_CENTER=0`): in a vehicle the camera stays where you left it.
- **Horn / radio / headlights** (`horn = G`, `radio_wheel = Q`, `headlights = H` in `controls.ini`; unbound by default): while driving with `keyboard_driving` on, hold to sound the horn (`LS`), send D-pad Left (radio on foot, indicator / vehicle menu at the wheel), or toggle headlights (`B`). The key's on-foot action is replaced at the wheel.
- **Pilot-seat flight keys** (`flight_throttle_up/down`, `flight_yaw_left/right`, `flight_pitch_down/up`, `flight_roll_left/right`, `flight_fire`, `flight_gear`; unbound by default, the **Classic PC** profile binds the keys below): in the pilot's seat of a plane or helicopter the keys send the title's aircraft pad inputs: throttle / climb `RT`, brake / descend `LT`, yaw left / right `X` / `B`, pitch and roll on the left stick, fire `RB`, landing gear `L3`. Classic PC profile defaults: `W` or `Num8` nose down, `S` or `Num5` nose up, `A` or `Num4` roll left, `D` or `Num6` roll right, `Q` or `Num7` yaw left, `E` or `Num9` yaw right, `Num+` / `Num-` throttle up / down (`LMB` / `RMB` are `RT` / `LT` unless claimed by a flight binding), `Space` or `Num0` fire, `G` landing gear. NumLock must be on for the numpad keys. `flight_mouse = 1` (or `XIAOHU_FLIGHT_MOUSE=1`, off by default) flies pitch / roll with the mouse instead of turning the camera.

These need build 1.0.2.1 (checked at start) and change nothing when left off.

### Puzzle drag (swipe / drag / turn minigames)
`left_stick_drag` / `right_stick_drag` (unbound by default; the **Classic PC** profile binds `Mouse4` / `Mouse5`, the side buttons): hold the key and move the mouse; that stick follows the mouse like a thumb on the stick, stays where you leave it while the key is held, and recenters on release. The camera pauses while a drag key is held. `stick_drag_range` (mouse counts from center to a full stick, default 400; `XIAOHU_STICK_DRAG_RANGE`) sets how far to move. A side button bound to a drag no longer presses `LB` / `RB` (Tab / Q still do in the Classic PC profile).
### Customizing Keybinds & Sensitivity (`controls.ini`)
`controls.ini` is **optional** (defaults work automatically without creating it). To customize bindings or sensitivity:
1. Copy [`docs/controls.example.ini`](controls.example.ini) into your main **`Xiaohu\`** folder and rename it to **`controls.ini`** (next to `options.ini`).
2. Edit any key or sensitivity value and restart the game.

### Showing PC Key-Cap Button Prompts In-Game
To replace in-game Xbox controller icons with PC Keyboard key caps, set in `Xiaohu\bin\launch.ps1`:
```powershell
$env:XIAOHU_PROMPTS = 'keys'
```

---

## 2. PlayStation DualSense / DualSense Edge / DualShock 4

Enhanced `victory.exe` includes **native HID support** over **both USB and Bluetooth** — no third-party remappers needed!

1. **Close DS4Windows and Steam completely** before launching! Both tools intercept or create virtual Xbox controllers that conflict with native HID polling.
2. Connect your DualSense or DualShock 4 via USB or Bluetooth and launch `series-s.cmd` or `series-x.cmd`.
3. **PlayStation Prompts** (`Cross`, `Circle`, `Square`, `Triangle`, `L1`–`R2`, `Touchpad`) activate **automatically** when `XIAOHU_PROMPTS=auto` detects a PlayStation controller.
4. **Adaptive Triggers** (`XIAOHU_DS_TRIGGERS=1`) are enabled by default in `launch.ps1`.
5. **Optional Customization** (in `Xiaohu\bin\launch.ps1`):
   - `$env:XIAOHU_DS_LIGHTBAR = 'FF0080'` (hex RGB color, or `'off'` to turn off the LED bar)
   - `$env:XIAOHU_DS_TRIGGER_RUMBLE = '1'` (mirrors game rumble motors onto adaptive triggers)
   - `$env:XIAOHU_PROMPTS = 'xbox'` (if you prefer Xbox ABXY icons on a PlayStation pad)

---

## 3. Native `mods\` Loader & Trainers (WorldSmith / Z-ROX / Kerosene)

Enhanced `victory.exe` loads `.dll` and `.asi` mods natively at startup — no `xinput1_4.dll` proxy needed:

1. Create a **`mods`** folder inside your `Xiaohu\` folder (`Xiaohu\mods\`).
2. Drop your trainer `.dll` or `.asi` (e.g., `worldsmith.dll`) into `Xiaohu\mods\`.
   - **Script-hook plugin folders:** when a recognized script-hook plugin host DLL is present in a mods folder and loads successfully, `victory.exe` leaves every `.asi` file in that same folder to the host so plugins are not loaded twice or before the host they import. If the host DLL fails to load, `victory.exe` falls back to loading those `.asi` files itself. To have a standalone `.asi` loaded directly without a plugin host in the same folder, put it in another mods folder, such as `%LOCALAPPDATA%\victory\mods`.
3. **Z-ROX Controller Hold (`XIAOHU_TRAINER=1`):** When `XIAOHU_TRAINER=1` is set, `victory.exe` maps the shared Z-ROX memory page (`0x5A52_4F58_0000`) so navigating the Z-ROX menu on a gamepad pauses D-Pad / A / B / LB / RB inputs in-game automatically.
4. Set `$env:XIAOHU_NO_MODS = '1'` if you want to temporarily boot with all mods disabled.
