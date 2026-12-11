# Frequently Asked Questions (Community Q&A)

Answers to the most common questions from Reddit and GitHub Issues.

---

### 1. Why is `xiaohu`'s RAM usage (~10 GB) and FPS so much better than earlier builds? How does it handle UMA?
Console titles expect a 16 GB **Unified Memory Architecture (UMA)** where CPU and GPU share the same physical RAM. Earlier layers spent heavy CPU/PCIe time comparing, guarding, and mirroring memory pages every frame. `xiaohu` avoids that overhead in four ways:
1. **Direct Graphics Heap Feed (`heapfeed.rs`):** Feeds the title's graphics heap (`0x10340000+0xae00000`) into a single GPU buffer over the async copy queue at title announcements — no page guards, no byte-by-byte CPU diffing, and no readbacks.
2. **D3D12 Tiled / Reserved Resources (`sparse.rs`):** Ray-tracing acceleration structures (BVH), triangle position pools, and streamed geometry use hardware tiled resources (`Tier 2+`), mapping physical VRAM tiles only where used.
3. **Pooled Placed Textures (`texheap.rs`):** Cuts textures from 64 MB `D3D12MemAlloc` heaps within your GPU's VRAM budget.
4. **Disk-Backed PSO Release (`pipeline/make.rs`):** Unasked graphics pipelines are compiled once to disk blobs and immediately freed from host RAM — saving **~11.7 GB of system RAM** compared to keeping all ~95,000 PSOs resident!

---

### 2. Is Ray Tracing on by default? What resolution does `series-s` vs `series-x` run at?
- **Ray Tracing:** **Yes!** Hardware Ray Tracing (DXR `Tier 1.1+` via `bvh.rs` / `rt.rs`) is **enabled automatically** in both `series-s` and `series-x` whenever your GPU supports hardware ray tracing.
- **Resolution:**
  - **`series-s.cmd`** outputs a `1920x1080` picture (upscaled via DLSS or FSR from internal render scale, e.g. 720p at Quality or 540p at Performance).
  - **`series-x.cmd`** defaults to `3840x2160` (4K) output (upscaled via DLSS or FSR from internal render scale, e.g. 1440p at Quality or 1080p at Performance).
  - **Playing Series X below 4K (to reduce VRAM usage):** You can set output resolution to `2560x1440` (`1440p`), `1920x1080` (`1080p`), `1664x936` (`936p`), or `1280x720` (`720p`) via **`F10` → Picture → `Resolution`** (requires restart), `settings.ini` (`resolution = 1440p`), or `$env:XIAOHU_RESOLUTION = '1440p'`. The retail UI pool (`+0x247AD4A`) is patched automatically so HUD/menus stay scaled properly while render-target/G-buffer VRAM drops substantially. Combine with **`--card-budget <MB>`** / **`--stream-budget <MB>`** or **`Texture Detail`** in `F10` if needed.
  - When you press **`Alt + Enter`** for Borderless Fullscreen, the window stretches cleanly to fill your monitor.

---

### 3. How do I go Fullscreen?
- Press **`Alt + Enter`** at any time in-game to toggle Borderless Fullscreen.
- Or, in Enhanced `victory.exe`, add `$env:XIAOHU_DISPLAY_MODE = 'borderless'` inside `Xiaohu\bin\launch.ps1` to start in Borderless Fullscreen automatically every time.

---

### 4. I don't see `series-s.cmd`, `series-x.cmd`, or `configure.cmd`!
Two possibilities:
1. **Windows hides file extensions by default:** Look for files simply named **`configure`**, **`series-s`**, and **`series-x`** (with gear/command icons) in your `Xiaohu\` folder.
2. **You downloaded only the GitHub source ZIP or standalone `victory.exe`:** GitHub only hosts the open-source `xiaohu` code and `victory.exe` binary. You must extract the base Xiaohu runtime folder first (which contains `configure`, `series-s`, `series-x`, `bin\dlss`, `bin\fsr`, and `bin\shader-replace`), then place the Enhanced `victory.exe` inside **`Xiaohu\bin\`**.

---

### 5. Do I still need NVIDIA Profile Inspector? Why did Profile Inspector not stop my crashes?
- **With Enhanced `victory.exe`:** **No** — just run `& "C:\path\to\Xiaohu\bin\victory.exe" nv-profile --mb 2048` (or `1024` on 8 GB GPUs) once from an **Administrator PowerShell**.
- **Why manual Profile Inspector failed for many people:** Early guides copied from older builds told users to add `victory.exe` in step 10 instead of **`victory.exe`**! Because the executable is named **`victory.exe`**, adding `victory.exe` leaves `victory.exe` at the default 512 MiB heap (our startup `[advisor]` warns you if `victory.exe` is still at 512 MiB).
- **Manual NVIDIA Profile Inspector steps (if using stock `victory.exe`):**
  1. Open `nvidiaProfileInspector.exe`, click **Create new profile** (sun/star icon), name it `xiaohu`.
  2. Enable the **Show unknown settings** filter icon (top bar) so hidden driver hex keys appear.
  3. Find **`0x001ABC0F`** and set it to **`0x80000000`** (2 GB, for 12 GB+ GPUs) or **`0x40000000`** (1 GB, for 8–10 GB GPUs).
  4. Click **Add application to current profile** and select **`Xiaohu\bin\victory.exe`** *(NOT `victory.exe`!)*.
  5. Click **Apply changes** (top right).

---

### 6. Why does my game crash after 5–10 minutes on an 8 GB GPU (e.g., RTX 3070 Laptop / 4060), or have random frame drops while driving?
- **Crashes after 5–10 minutes:**
  1. Verify the NVIDIA shader heap (`0x001ABC0F`) is actually applied to **`victory.exe`** (`& "C:\path\to\Xiaohu\bin\victory.exe" nv-profile` should say `1024 MiB` or `2048 MiB`, not `512 MiB`).
  2. Open `Xiaohu\options.ini` and set **`stream_budget = 2000`** (or `2200`) so streamed textures don't exceed 8 GB VRAM as you drive across the map.
  3. Press **`F10`** in-game and set **Texture Detail** to **`-1`** if VRAM still hits 100%.
  4. On 16 GB RAM PCs, make sure your Windows **Pagefile (Virtual Memory)** is enabled on an SSD (System Managed or 16–32 GB).
- **Stutters / frame drops in new areas:**
  - Ensure the game and `Xiaohu\cache` are on an **NVMe SSD** (not an HDD).
  - After updating GPU drivers, delete `Xiaohu\cache` once so pipelines rebuild cleanly for the new driver.
  - Opt-in worker wait polling: `XIAOHU_WAIT_SPIN_US=50` (alias `VICTORY_WAIT_SPIN_US`; off by default, capped at 200 µs) polls title-imported non-alertable single-object waits briefly before blocking (no caller-RVA filter; finite timeouts can be extended by the spin window plus one in-flight poll). Start at 50 µs and benchmark the same route because longer spins can hurt frame time.

---

### 7. Copying saves crashed Xiaohu or started a new game from scratch!
- **Started from scratch:** The active profile directory is normally `Xiaohu\data\7952987A\` when using the bundled `series-s.cmd` / `series-x.cmd` launchers, which set `XIAOHU_DATA_DIR` to the package's `data` folder. For a custom launcher, check its `XIAOHU_DATA_DIR` (or `VICTORY_DATA_DIR`); `victory.exe config` prints the effective `data_dir` when run in the same environment. If unset, the Windows default is `%LOCALAPPDATA%\victory\data`. Copy **both** `saves\` **and** `storage\` into that profile directory, with no extra nested folder.
- **Crashed on launch after copying:** Do **NOT** copy `settings.ini` or `temp\` from Darner/VIctory — only copy the **`saves`** and **`storage`** folders! Delete `Xiaohu\data\7952987A\settings.ini` if you accidentally copied another port's settings file.
- **F10 playtime:** the menu header shows this session's and the total time with the title running (loading, pause and minimised time included). The total is kept in `playtime.txt` beside the profile's `settings.ini` (normally `Xiaohu\data\7952987A\playtime.txt`), saved once a minute and at exit. With Xiaohu closed, copy that file to back the total up, or delete it to start from zero.

---

### 8. Is FitGirl's repack the same as the raw/CyberLeek files? Does `xiaohu` work with both?
Yes — once unpacked, both contain the same Xbox Series `game_scarlett_master.exe` (`b99f876b...`) and `.rpf` files. Just make sure `<game_dir>\data\ttdb\graphics\ttdb_graphics.ttpf` (`34,411,776` bytes) is present and intact (if you paused/resumed your torrent, run a **Force Recheck** in qBittorrent).

---

### 9. Where did the source code come from, and what if I don't trust prebuilt `.exe` files?
- The original `src.zip` (`commit 1c2a608`, `GPL-3.0-or-later`) was published by CNF in Fluxer announcements.
- Every single line added in our Enhanced Fork (`main`) is public and auditable via GitHub commit diffs. If you never run prebuilt `.exe` binaries from the internet (good security practice!), simply install Rust + Visual Studio C++ Build Tools + Windows SDK and run `cargo build --release -p xiaohu` yourself.

---

### 10. Why does one key trigger two actions (for example, Space both jumps and confirms)?
On foot, `controls.ini` bindings are independent, not context-sensitive overrides: if the same physical key is assigned to several actions, every matching Xbox button is sent while that key is held. (In a vehicle some keys change role: the handbrake key sends **A**, and Shift and Ctrl lean.) In the reported configuration, `sprint = SPACE` and `confirm = SPACE` both send **A**, while `jump = SPACE` sends **X**, which is melee in this title, not jump; together, Space sends **A + X**. With the **Modern PC** layout (the default), give actions that should stay separate different keys, for example `sprint = SHIFT`, `confirm = ENTER` and `jump = SPACE` (`jump` is Xbox X), as that layout ships. The **Classic PC** layout binds `sprint = SPACE` on purpose, because under the title's Default pad scheme **A** jumps; on Classic, keep `sprint` on Space and move `confirm` and `jump` off it instead. See [Controls & Input](controls-and-input.md) for the default layout and custom binding instructions.

---

### 11. Why does Xiaohu refuse to start when started from another launcher?
`victory.exe` checks for the launcher token set by `Xiaohu-Launcher.cmd`, `PLAY_FRAMEGEN.cmd`, and `PLAY_16GB.cmd` because starting `victory.exe` directly from another launcher skips card/RAM profiles, upscaler and frame-generation routing, and shader preparation. Start the game with `Xiaohu-Launcher.cmd` (or `PLAY_FRAMEGEN.cmd` / `PLAY_16GB.cmd`) inside its folder. Advanced users and scripts that intentionally start `victory.exe` directly can pass `--direct` or set `XIAOHU_ALLOW_DIRECT_START=1`.
