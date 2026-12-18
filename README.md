# Kadrs Studio

Kadrs Studio is a local-first, non-destructive video editor written in Rust. This is the source snapshot of 0.81.0, not a finished replacement for other editors and not a Windows installer.

The current editor supports a multitrack timeline, manual editing, local previews, project save/reopen, subtitle editing, MP4 export, and a set of original effects and transitions. Some workflows have deliberately limited format/rate profiles. In this snapshot Transition Lab can animate one direct A/B blend with 2–4 keys. The five experimental flagship workflows are not complete.

## Build and run on Linux

Use a current stable Rust toolchain, and install the native desktop dependencies and FFmpeg tools described in [BUILD.md](BUILD.md). FFmpeg, sample clips, and model weights are not part of this repository.

    cargo build --locked --bin kadrs
    cargo run --locked --bin kadrs

To reopen a local project, pass its path after the Cargo separator:

    cargo run --locked --bin kadrs -- --project PATH_TO_PROJECT.kadrs

The same accepted 0.81 engine/interface was exercised through the real Linux GUI and FFmpeg. Its full Linux suite reported 1,268 passed, 0 failed, 9 ignored (including optional external-fixture cases). The initial public repository is a source-only publication. No Windows build was prepared for it and no published workflow starts one.

## Tests

    cargo test --locked --jobs 1

Most integration tests create their own temporary fixtures. Real-media tests use system FFmpeg and ffprobe. Optional fixtures, their users' inputs, and the optional model are not distributed. See [BUILD.md](BUILD.md) and [offline subtitles](tools/kadrs-asr/README.md).

## Licensing and provenance

This initial snapshot does not assign an open-source license to Kadrs Studio's original code. Public repository visibility does not change the separate licensing of dependencies. [Third-party notices](THIRD_PARTY_NOTICES.md) and accompanying notices are retained; the optional ASR worker has its own dependency notices. 
The built-in [Impact](docs/requirements/IMPACT_ORIGINAL_CATALOG_PROVENANCE.ru.md) and [Transition Lab](docs/requirements/TRANSITION_ORIGINAL_CATALOG_PROVENANCE.ru.md) recipes are original parameterized recipes, not bundled footage, sound recordings, or preset files from another editor.
