# Resumable bulk synthesis

`spqx batch` phase 1 loads one model and processes items **sequentially**. It is
not true batched decoding; `--batch` currently must be `1`. It does not claim
Python batch-16 throughput parity. No playback, registry enrollment, automatic
retakes or backend substitution occurs.

```sh
spqx --offline batch jobs.jsonl --out output --voice narrator --seed 42
spqx batch --schema
```

Input is UTF-8 JSONL. Every row requires `id`, `text`, and `language`:

```json
{"id":"clip-001","text":"The path leads through the forest.","language":"en"}
{"id":"clip-002","text":"Der Weg führt durch den Wald.","language":"de","voice":"narrator"}
```

Instead of a named reference, a row may specify `ref_audio` plus its matching
`ref_text`, or `instruct` for a VoiceDesign checkpoint. These choices are mutually
exclusive. Explicit per-row choices override the command's fallback `--voice`;
otherwise the configured default applies. Relative reference paths resolve from
the JSONL directory. Named voices use the existing legacy reference registry,
not canonical frozen voice IDs. Sources are read-only and content-bound.

IDs become filenames: 1–128 ASCII characters, starting alphanumeric and then
alphanumeric, `.`, `_` or `-`. Duplicate/case-colliding IDs and reserved Windows
filenames are rejected. Unknown fields, malformed JSON and unsafe IDs fail before
outputs are created. A row with a valid ID but invalid text/language/reference is
recorded as a rejection. Limits are 64 MiB per input, 100,000 rows, 64 KiB per line,
16 KiB target text and 64 MiB reference WAV.

## Model and resource boundaries

- Native MLX shares one model/encoder owner across reference/language prefixes or
  VoiceDesign descriptions. Base reference jobs and VoiceDesign jobs cannot mix
  in one invocation: select the corresponding configured checkpoint.
- GGML phase 1 supports one fixed conditioning/language scope per invocation.
  It shares its loaded context across items and receives the actual per-item
  sampler seed. It never creates a model per voice. Legacy tch is unavailable.
  CUDA availability/hang qualification is separate from this interface.
- `--voice-cache-size 64` bounds unique prepared conditioning entries. Exceeding
  it fails before loading a model; there is no silent eviction/re-encoding loop.
- `--max-seconds-per-char 0.3` rejects raw generated audio exceeding
  `text.chars().count() * K + 3` seconds. The existing 1,536-frame ceiling remains.
  A rejected stream is not published as a WAV. EOS alone does not prove a complete
  transcript, natural ending or acceptable perceptual quality.
- Optional `--max-memory-gb 4` applies a **process-local MLX allocator cap in GiB**
  and disables its free-allocation cache while active. Other engines reject this
  option rather than pretend to enforce it. It is not a whole-device reservation
  or total-RSS hard limit: reserve external capacity and allow host/allocator
  overhead. Native allocation failure can terminate the process; resume remains
  receipt-driven. A capacity change on resume does not retry previous rejections.

## Seeds, outputs and resume

The item seed is `(base_seed + LE64(SHA256(id)[0..8])) mod 2^63`. It is stable
across process restarts, actually reaches the engine, and is recorded per item.
Repeatability is engine/model/device scoped, not a cross-engine promise. Seeds
are 63-bit JSON integers: JavaScript consumers must preserve them losslessly
rather than round through an IEEE-754 Number. For a
matched reference fixture, compare with `say --cold --voice NAME --seed ITEM_SEED`;
`--seed` now also works with ordinary reference voices, not only frozen inputs.

Outputs:

- `wav/<id>.wav`: only complete, finite, noncollapsed accepted audio.
- `clips.jsonl`: ID, original text, language, seconds, sample rate, WAV SHA256,
  engine, model content hash, seed, conditioning hash and timing/memory evidence.
- `failures.jsonl`: ID, seed, explicit reason. No rerolls.
- `run.json` and `.receipts/`: versioned resume identity and authoritative durable
  item receipts. The two JSONL manifests are recoverable projections.
- `quarantine/`: any uncommitted final WAV found after an interrupted attempt;
  never part of the accepted manifest.

Run the same command again to resume. A durable attempt precedes preparation and
synthesis. Completed WAVs/receipts are verified and skipped; rejected items remain
rejected. An interrupted attempt becomes `interrupted_no_reroll`, not a new take.
A crash can therefore lose at most the one in-flight phase-1 item. A crash after a
terminal receipt but before manifest append is repaired without generation.
Incomplete final projection lines are repaired; complete corruption, duplicate
records, mismatched WAVs, changed jobs/sources/model/sampler/binary or a competing
writer fail closed. Never silently regenerate a missing completed WAV.

The output directory must be new/empty or belong to the same run. Files use
private permissions and an exclusive directory lock. Do not edit receipts or
manifests manually; use a fresh output for a changed generation contract.
Crash recovery has been exercised on macOS with Unix fsync/locking semantics;
Windows and additional filesystems need native qualification.

Stdout is JSONL progress (`start`, `model_loading`, `model_loaded`, `attempt`,
`completed`, `rejected`, `skipped`, `summary`); native diagnostics remain on
stderr. An operationally completed run may contain rejections: inspect the
summary's `success`, counts and manifests rather than assuming exit 0 approves
all clips. Register resulting training/evaluation corpora in the central dataset
registry with their licence, provenance, consent and QA; the generator cannot
infer those permissions from a reference file.

## Checks

`just test-portable` includes model-free input, identity, corruption, lock,
manifest repair and real process-kill recovery tests. A small native fixture can
compare batch WAVs against independently seeded cold `say`, verify a duration
rejection and prove that a fully completed resume loads no model. Obtain compute
admission first; provide lawful named references and a fresh output directory:

```sh
SPQX_BATCH_TEST_CONFIG=/private/config.toml \
SPQX_BATCH_TEST_VOICE=narrator \
SPQX_BATCH_TEST_OUTPUT=/private/new-proof \
SPQX_BATCH_TEST_MEMORY_GB=4 just test-native-batch mlx
```

This is functional/parity proof, not the larger throughput/CER qualification
required for future true batch sizes 8/16.
