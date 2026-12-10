# Test switches (v3.1.11)

All of these are OFF unless you set them. Set one (or a pair, where said) at a time, play the same scene as
without it, and send REPORT.cmd output for both. Value to turn one on: `1` unless written otherwise.

## Memory on 8 GB graphics cards (RTX 3070, 3060 Ti, 4060 and similar)
- `XIAOHU_SMALL_TEXTURE_HEAPS=1`: streamed textures are cut from 32 MB video-memory blocks instead of 64 MB, so less
  memory sits reserved but unused. Try it if video memory runs over budget (stutter, frame-generation resets).
- `XIAOHU_SMALL_PC_HEAPS=1`: the layer's upload / readback / shared heaps (system-RAM side) are made in 32 MB blocks
  instead of the larger default. Same players as above; can be combined with the one before.
- `XIAOHU_PLACED_TARGET_PRIORITY=1`: asks Windows to keep render targets (the screen-size pictures drawn every frame)
  in video memory first when memory runs short, paging out other textures instead. 8 GB cards that hitch hard when
  memory is full.
- `XIAOHU_LIVE_STREAM_BUDGET=1`: when Windows reports the card over its memory budget, the game is allowed to stream
  in less world data until it is back under (never below half the start budget). 8 GB cards that go over budget in
  long sessions.

## Hitches (short freezes) while textures stream in
- `XIAOHU_LOADED_TEX_AHEAD=1`: textures that finished loading are fully created on the loading thread before the
  game first uses them, instead of during drawing. Anyone with hitches when driving into new areas.
- `XIAOHU_TRIM_BUDGET_ON_DEMAND=1`: skips a video-memory query while trimming textures when nothing needs trimming.
  Anyone with small regular hitches; very small CPU saving otherwise.

## Frame generation
- `XIAOHU_FG_RECOVERY=1`: if frame generation fails several frames in a row after it had been working, it tries the
  same mode again instead of switching off for the rest of the session. Anyone whose frame generation stops working
  partway through a session (generated frames disappear).
- `XIAOHU_MVFG_EXACT_SPLAT=1` (MVFG generator only): a more exact motion footprint in generated frames; can reduce
  thin ghost edges on the right / bottom of moving objects, may show small holes instead. MVFG users with ghosting;
  please send screenshots with and without.

## Frame-rate cap
- `XIAOHU_SKIP_MISSED_CAP_WAIT=1` (only matters with an FPS cap set): when a frame is already late for the cap, it is
  shown at once instead of waiting one more cap interval. Players using an FPS cap who see uneven pacing below the cap.

## Async compute experiments (CPU-limited PCs; advanced)
- `XIAOHU_COMPUTE_QUEUE_TYPE=compute`: runs the game's async compute on a separate compute queue on the card (same as
  the older `XIAOHU_COMPUTE_QUEUE=compute`; `direct` forces it off even if the older switch is set). Only takes effect
  with async compute on (`XIAOHU_SUBRENDER_WORKERS=5`, or 8 workers plus `XIAOHU_TITLE_ASYNC_COMPUTE=1`).
- `XIAOHU_COMPUTE_SKIP_ORDERED=1`: skips some CPU bookkeeping between the two GPU queues when the order is already
  guaranteed. Try together with the switch above, 8 workers and `XIAOHU_TITLE_ASYNC_COMPUTE=1`; compare against the
  same set without it.

## Processor placement
- `XIAOHU_FRAME_CACHE=1`: keeps the game's recording threads and the layer's frame threads on cores that share one L3
  cache (one CCX on a Ryzen 3000 such as the 3600; the P-cores under one cache on Intel 12th-14th gen). Ryzen 3000 and
  Intel hybrid players. No effect on CPUs whose cores already share one cache (for example the Ryzen 5 5600X).

## Slow-frame log (for reports)
- `XIAOHU_SLOW_FRAME_TRACE=1`: for every frame that takes over 50 ms, one log line says what that frame and the one
  before it spent their time on. Turn it on when you see hitches, play, then send the REPORT.cmd output and the log.

## Changed defaults in this build (no switch needed)
- `XIAOHU_SUBRENDER_WORKERS_AUTO` is OFF again (3.1.9 had it on): every PC uses 8 recording threads, as in 3.1.8.
  `=1` brings back the 3.1.9 behaviour (5 threads on CPUs with 6 or fewer fast cores).
- MFG Unlocker: with FSR or MVFG chosen as the frame generator, the unlocker and Streamline are no longer loaded.
  `XIAOHU_MFG_ANY_GENERATOR=1` brings back the old behaviour (only to compare).
