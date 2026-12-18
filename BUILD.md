# Build notes

Kadrs Studio 0.81.0 is a Rust 2021 application with a pinned Cargo.lock. On Linux use a current stable Rust toolchain, pkg-config, a supported X11 or Wayland desktop with OpenGL, and the distribution development packages needed by the selected backend. Native file dialogs also depend on a working desktop portal/backend. To test offline after dependencies have been cached, add --offline to the Cargo commands.

FFmpeg, ffprobe and (for audible playback) ffplay are external native tools. Place them on PATH or configure FFMPEG_DIR as a directory containing the tools. MP4 export uses a build with libx264 and AAC; workflows with normalization and color conversion can need zscale. System packages vary: check supported formats and filters for your own installation. No FFmpeg binary or codec is redistributed here. See [FFmpeg's official licensing notes](https://ffmpeg.org/legal.html) for obligations if you later redistribute an FFmpeg build.

    cargo build --locked --bin kadrs
    cargo test --locked --jobs 1
    cargo fmt --all -- --check

If the normal test suite reports ignored tests, do not read them as passed. Some long physical-source checks expect explicitly supplied fixture roots. For 1440p120 fixtures, see scripts/qa_native_portable_1440_linux.sh and scripts/qa_native_portable_1440_audit.py; these scripts do not download raw media. The separate optional ASR worker and manual local model pins are documented in tools/kadrs-asr/README.md. No model files or third-party media are included.

The archived 0.81 snapshot was accepted on Linux. Windows is a target, but this initial publication does not include verified Windows binaries, automatic Windows compilation, or installers.
