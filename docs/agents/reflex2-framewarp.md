# Reflex 2 camera ABI

The declarations in `crates/xiaohu-gpu/src/slfg/abi.rs` mirror the camera structures and function signatures in Streamline v2.14.16. The ABI tests pin feature ID 6, both structure GUIDs, the structure versions, sizes and field offsets. The loader does not request Latewarp.

The camera input takes the rendered and previous world-to-view and view-to-clip matrices. The prediction output holds two matrices. The SDK matrices have four rows and the matrix helpers put translation in row 3. Before supplying game data, validate the view identity, projection, handedness, depth convention, timing and history across cuts and resize.

A Frame Warp backend needs a supported SDK and runtime contract, an adapter capability check, a latest-input camera and validated resource formats, states and lifetimes for composition. When those are available, the intended control is a persisted F10 Off/On setting, initially off, separate from Reflex Low Latency. Validate frame-generation compatibility, latency, frame times and image quality on hardware before enabling it.

[Streamline v2.14.16 camera declarations](https://github.com/NVIDIA-RTX/Streamline/blob/625db07d4bca5abc67d781c42af7e7fb0761f1b6/include/sl_reflex.h)
