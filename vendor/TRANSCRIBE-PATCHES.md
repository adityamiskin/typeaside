transcribe-cpp-sys 0.6.0 is vendored from crates.io, without the ggml backends
TypeAside never builds. Linux and Windows embed ggml's Vulkan shaders, which made
up a third of the program, so two patches in `ggml/src/ggml-vulkan` shrink them:

- `vulkan-shaders-gen.cpp` skips the mixture-of-experts shaders (`matmul_id*`,
  `mul_mat_vec_id_*`). No transcribe.cpp model has a MUL_MAT_ID node; using one
  aborts with "shader is not in this build".
- The generator packs the rest into zstd chunks of about 1 MB, and
  `ggml-vulkan.cpp` unpacks a shader when its pipeline is first built. `zstd.c`
  is the single-file build of zstd 1.5.7.

Keep these patches when upgrading transcribe-cpp.
