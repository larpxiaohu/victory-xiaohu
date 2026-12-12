# Staging the shader output reuse map

1. Integrate the runtime reader and the xiaohu-pipeline example from
   post/cx-shaderkey (5c92b61d5) into the final 3.2.1 candidate before
   collecting data. Start with its empty reuse.txt. The release build lane
   supplies the two staged victory.exe files with their own target/shader-replace
   folders and DLLs, and shader_reuse.exe from
   `cargo build --release -p xiaohu-pipeline --example shader_reuse`.
2. On one fixed adapter and driver, choose an immutable corpus containing
   created-pipelines.bin and created-shaders.bin from the same recording.
   Include quad-pipelines.txt and drawn-pipelines.txt if available. Supply
   only trusted release settings. Record the GPU, driver, build commits and
   SHA-256 hashes of executables, sidecars, settings and corpus with the
   release evidence. Reserve space outside the repository for two cold caches.
3. From the script checkout, preview the commands (example paths):

       py -3 scripts/shader-reuse-map.py E:/stages/320/target/release/victory.exe E:/stages/321/target/release/victory.exe E:/tools/shader_reuse.exe E:/inputs/recordings E:/scratch/map-01 --settings E:/inputs/settings.txt

   The preview uses path arguments without checking file contents. Append
   `--execute` in the release lane with a new work directory. The parent of
   the work directory must exist. Each executable runs offline preload with
   fresh private caches and reuse disabled. The standalone translate command
   is diagnostic and does not persist the runtime lookup keys. The generator
   groups complete VSH1 files (including metadata) by BLAKE3 and emits sorted
   old and new lookup keys. Inspect each preload.log and the key counts.
   An empty reuse.txt saves no translations. Preserve the work directories
   for validation. After a failure, inspect the logs and retry in a new one.
4. For extra host/settings coverage, repeat in separate work directories.
   Combine the old snapshot shards in one fresh old directory and the RC
   shards in a separate RC directory, preserving each two-character
   shard and 62-character filename. For every duplicate key across runs
   or releases compare complete file bytes; abort on disagreement. Run
   shader_reuse.exe OLD_SHADERS RC_SHADERS NEW_MAP on the combined shards.
   Unobserved keys continue through ordinary translation.
5. Copy the verified map into crates/xiaohu-gpu/src/shader_cache/reuse.txt
   and commit it on the release candidate **before** stage.ps1 archives the
   commit. Use a full stage build from that commit with the same replacement
   shaders. The map is compiled into victory.exe. Before distributing the
   signed archive, repeat the script using its staged final executable,
   identical inputs and a fresh work directory per profile. Require identical
   RC key sets and byte-for-byte identical RC VSH1 payloads to the pre-map
   snapshots, and matching regenerated maps. Investigate any difference.
6. For a migration check, copy an old shader snapshot plus the original
   recordings into a fresh cache. Run the final executable's offline preload
   with XIAOHU_SHADER_OUTPUT_REUSE=1; verify every expected RC key against
   its cold reference. Repeat from the same starting snapshot with reuse
   disabled. Record promoted entries, misses and wall time. Runtime enablement
   remains opt-in. The procedure measures preload only.
