# Kadrs offline speech worker (Linux evidence for 0.28)

The editor sends a bounded, local mono PCM16 16 kHz WAV to this executable.
The CPU inference, feature calculation, greedy timestamp decoding, and
editor are Rust. No ASR service, external recognition runtime, API key,
runtime model download, or network code is used. FFmpeg only prepares the
local editor audio before this companion is invoked.

The worker accepts English or Russian explicitly. It transcribes without
translating. It accepts a single selection of up to 30 seconds. Cues use
decoded 20 ms timestamp tokens, capped at the end of actual input; these
are estimates, not word alignment. Check and edit the draft before
applying it. Small-model accuracy depends on voice, audio quality and
language. Silence generally returns no rows; generated text is not
confidence-verified.

## Installation

The normal editor compile has no new ML dependency. Build this separate
companion against its checked-in lockfile:

```sh
cargo build --release --locked --manifest-path tools/kadrs-asr/Cargo.toml
```

Place the native `kadrs-asr` executable beside the editor's executable.
Release code only looks there, never in the current folder, project,
media/model folders or PATH. The debug editor can set the developer-only
`KADRS_ASR_BIN` to an absolute path of a verified native `kadrs-asr` binary.

Create one ordinary local model directory, manually place the following
three exact files in it, then choose that directory in Auto Captions.
Do not substitute an English-only model, repacked weights or a pickle.

| File from OpenAI's Whisper Base multilingual repository | Bytes | SHA-256 |
| --- | ---: | --- |
| [config.json](https://huggingface.co/openai/whisper-base/resolve/e37978b90ca9030d5170a5c07aadb050351a65bb/config.json) | 1983 | `a153c53883a6799b6f056b4a8d1a515c9926d03994682ba88a7616618d7da0c1` |
| [tokenizer.json](https://huggingface.co/openai/whisper-base/resolve/e37978b90ca9030d5170a5c07aadb050351a65bb/tokenizer.json) | 2480466 | `27fc476bfe7f17299480be2273fc0608e4d5a99aba2ab5dec5374b4482d1a566` |
| [model.safetensors](https://huggingface.co/openai/whisper-base/resolve/e37978b90ca9030d5170a5c07aadb050351a65bb/model.safetensors) | 290403936 | `07cadb9f25677c8d50df603e66a98fbd842cce45047139baeb16e6219a1e807b` |

Files remain separate from the release. The worker checks exact length and
hash of the bytes it parses, including the tokenizer/config; there is no
fallback that bypasses these pins. [Pinned model repo](https://huggingface.co/openai/whisper-base/tree/e37978b90ca9030d5170a5c07aadb050351a65bb)
labels its adapted Hugging Face distribution Apache-2.0; the
[original OpenAI Whisper release](https://github.com/openai/whisper)
states that its original model weights and code are MIT. This worker
uses pinned [Hugging Face Candle 0.9.1](https://github.com/huggingface/candle/tree/0.9.1)
(MIT OR Apache-2.0), the related [Tokenizer 0.21.4](https://github.com/huggingface/tokenizers/tree/v0.21.4)
(Apache-2.0), and no online example downloader. See the accompanying
[third-party notices and licenses](THIRD_PARTY_NOTICES.md).

For gated QA, the Cargo test named
`real_pinned_companion_decodes_both_languages_rejects_bad_pin_and_cancels`
requires `KADRS_ASR_BIN` (absolute companion, debug editor),
`KADRS_ASR_QA_MODEL` (absolute pinned directory), and
`KADRS_ASR_QA_FIXTURES` (absolute canonical 16 kHz directory containing
`en.wav`, `natural-ru-leading25.wav`, `silence.wav`, `noise.wav`). Ordinary tests don't fetch data.

