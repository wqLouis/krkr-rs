# Vendored dependencies

Two crates are maintained here in place and consumed through `[patch.crates-io]`
in the workspace manifest. They are not workspace members (`workspace.exclude`),
so the gate checks, `cargo fmt --all` and clippy never read them.

## `ffmpeg-next` 9.0.0 and `ffmpeg-sys-next` 9.0.1

Both are the published crate sources with the changes below. They are here
because the library they bind is the *host's* FFmpeg: the bindings are generated
from whatever headers `pkg-config` names, and the binary links against that
library. A host whose FFmpeg is newer than the release the crate was written
against carries enum values the crate's conversion tables do not name, and the
tables cannot be completed from the crate's side — the build fails on the
missing arms even though nothing in this tree uses the new values.

Rebuilding from the published crate is not an option for a header set that has
them, and patching the extracted registry source by hand does not survive the
next registry update. The fork applies the change the upstream design wants, in
the upstream style:

* `ffmpeg-sys-next/build.rs` reports, for each value the conversion tables could
  name, whether the generated bindings define it:

  ```text
  cargo:av_codec_id_astc=true     # the header set carries AV_CODEC_ID_ASTC
  cargo:av_pix_fmt_xyzp12le=      # it does not carry AV_PIX_FMT_XYZP12LE
  ```

  The test is on the generated `bindings.rs`, not on a release number, because
  values are added between releases — `AV_PIX_FMT_CUARRAY` and the advisory
  pixel formats landed inside the 9.x cycle, after this crate's snapshot.

* `ffmpeg-next` names each such value behind its own gate, exactly as it names
  the values of a released version behind `#[cfg(feature = "ffmpeg_8_0")]`: the
  enum variant, the arm that converts into it and the arm that converts back.
  A host without the value compiles the crate as published; a host with it
  compiles the arm too.

* `ffmpeg-sys-next/hwcontext_wrapper.h` names the CUDA handle types that the
  newer `<libavutil/hwcontext_cuda.h>` carries in `AVCUDAArrayFrameDescriptor`
  and `AVCUDAFramesContext`. The wrapper suppresses the `<cuda.h>` include with a
  fixed `CUDA_VERSION`, so the types have to exist without it; a typedef of an
  opaque handle is inert on a header set that does not use it.

### When a new FFmpeg adds a value

The build fails on the unnamed value's match arm, which is the intended signal.
Add the value to the list in `ffmpeg-sys-next/build.rs` and an arm (plus, where
the value is a variant of a crate enum, the gated variant and its reverse arm)
in `ffmpeg-next`. The gate is the value's presence in the bindings, so the
addition cannot break a host that does not have it.
