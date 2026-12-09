# Worker protocol

`spqx serve` and `spqx-tts-worker --serve` use stdin/stdout framing. Diagnostics go
only to stderr. This is a trusted local caller interface, not an authenticated
network API or an identity/enrollment service.

Each frame is `type:u8, request_id:u32LE, payload_bytes:u32LE, payload`. The input
limit is 4 MiB per frame. Control payloads are empty. IDs identify utterances;
clients must not reuse a live ID. Read stdout continuously and serialize speech
requests per worker; cancellation is read independently of synthesis.

## Compatibility

Existing clients need no changes:

| Input type | Payload |
| --- | --- |
| 1 | Raw UTF-8 text, always using the process startup voice/language |
| 2 | Empty: cancel this request ID |
| 3 | Empty: shutdown, cancelling active/pending speech |
| 4 | Version-2 JSON speak, described below |
| 5 | Empty: query capabilities |

| Output type | Payload |
| --- | --- |
| 1 | Empty startup ready, ID 0 |
| 2 | Audio start: sample rate u32LE; audio is always mono |
| 3 | Little-endian signed PCM16 samples |
| 4 | Empty audio done, including cancellation |
| 5 | UTF-8 error, scoped to the request; startup errors use ID 0 |
| 6 | JSON capabilities, only in response to an explicit type-5 query |

Preparation finishes before audio start. Errors before preparation emit no audio
start. A failing request gets an error rather than a successful done; prior audio
must not be replayed automatically. Cancelled requests emit no additional buffered
PCM and finish with done. Shutdown is different from EOF: EOF drains already
received requests before exiting, preserving the original pipe behavior.

CLI configuration/model-discovery failures may exit before framing starts and
report the CLI error on stderr instead of a type-5 startup frame.

Unknown opcodes and invalid speak JSON are request errors; malformed/truncated
framing, oversized input or invalid control payloads terminate the worker. On a
broken stdout pipe no further error/done delivery can be guaranteed.

## Version 2

Send type 4 with the existing request ID and a UTF-8 JSON object:

```json
{"version":2,"text":"Hello there.","voice":"voice-b","language":"en"}
```

`version` and `text` are required; `voice` and `language` are optional. Unknown
fields/versions and empty/NUL text are rejected. Version-2 text is limited to
16 KiB of UTF-8; legacy requests retain the frame-size bound. Language accepts the existing
language names/codes (including regional code variants) for auto, English,
German, French, Spanish, Italian, Portuguese, Japanese, Korean, Chinese and
Russian; unknown values are rejected, not silently interpreted as English.

Omitting voice selects the pinned startup reference. Omitting language selects the
startup language, not the last request's language. Neither override changes
subsequent type-1 requests. Voice names resolve read-only beneath the configured
legacy registry as `<name>/reference.wav` and `reference.txt`; per-request paths,
model/device overrides and registry writes are not supported. The registry and
any links it contains must be trusted. Frozen voice IDs are a different namespace
and are not silently converted to reference names.

Query type 5 after ready, and require the relevant boolean before using overrides:

```json
{"protocol":"spqx-worker","versions":[1,2],"speak_v2_type":4,"per_request_voice":true,"per_request_language":true,"voice_cache_capacity":8,"pinned_default":true}
```

Voice/language overrides currently require the native MLX reference engine on
Apple Silicon. GGML and legacy tch retain type-1 and text-only type-4 operation;
overrides fail explicitly. There is no model-per-voice fallback. Older workers
reject the capabilities query as an unknown type; a client may then keep its old
fixed-voice mode, but must not assume override support from an empty ready frame.

## Model and conditioning lifetime

```sh
spqx --backend mlx --offline serve --voice voice-a --voice-cache-size 8
# Low-level flag-only alias:
spqx-tts-worker --serve --model-path /models/base --ref-audio reference.wav \
  --ref-text-file reference.txt --voices-dir /voices --voice-cache-size 8
```

One process owns one immutable inference model and one shared set of reference
encoders. The default conditioning is pinned. Up to 8 additional voice/language
entries are retained by default; `--voice-cache-size 0` disables those entries,
and 64 is the maximum. A cache miss evicts the least recently used additional
entry before preparation. Entries share model/encoder ownership, not independent
model instances. Different languages reuse an already encoded matching reference
when available, rebuilding only language-dependent prefixes.

Keys bind audio content, matching transcript and normalized language. Named
references are reread/hashed on lookup, so edits invalidate their conditioning;
changes during preparation fail before PCM. The startup default remains pinned
for legacy requests. Restart to change the model/checkpoint. Source audio/text is
never rewritten or converted implicitly. Generated KV, vocoder state and speech
are not cached across utterances; precision, sampling and codec chunking are
unchanged.

The LRU is a count bound, not a fixed byte reservation: reference lengths and the
native allocator affect memory. Actual capacity needs target measurements and
compute admission. This stdio cache is separate from the single-entry ordinary
CLI synthesis service.

## Diagnostics and measurement

Stderr JSON `first_pcm` records request ID, seconds from worker dispatch through
actual first PCM write, `prepareSeconds`, `voiceCacheHit`, and `voiceSwitch`.
Preparation includes registry lookup/validation, and may include reference
encoding. `voiceSwitch` compares selected conditioning keys, including language;
it is not a claim that the preceding request was audibly played. First-PCM time excludes time waiting behind earlier requests and audio
device playback. Clients should also measure send-to-first-PCM latency.

Orderly exits report `spqx worker exit: reason=shutdown_frame` or `stdin_eof`.
Rust-returned startup/input/output/internal failures report `reason=worker_error`
and their error chain. A process-exit callback reports an unclassified process exit
before normal worker completion (including native `exit()`); retain preceding stderr and the OS exit
code/signal for its cause. SIGKILL, abort, crashes and OS termination may bypass
callbacks entirely. No in-process logger can reliably explain those exits.
