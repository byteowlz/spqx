# Changelog

## v0.4.0

- Run Qwen3-TTS locally using MLX on Apple Silicon or GGML on supported CPU and CUDA platforms. Release bundles include the matching runtime, not model weights or voice references.
- Fetch revision- and SHA-256-pinned model profiles on first use, or provision them explicitly with `spqx models download`. Offline mode does not fetch models.
- Freeze and replay full in-context voice conditioning with explicit engine compatibility checks. Use `spqx design` to generate new voices from descriptions on supported models.
- Reuse a prepared voice with the optional Unix local service; use `--cold` to bypass it. Framed workers support negotiated v2 requests while retaining legacy framing.
- Run seeded JSONL jobs with `spqx batch` and durable resume receipts. This release processes one item at a time; it does not support concurrent batch decoding.
- Edit and export saved speech projects with `spqx project`, including immutable takes, undo/redo and PCM WAV export. An editor GUI is not included.

The Windows CPU bundle requires the [Microsoft Visual C++ v14 Redistributable (x64)](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist). Install it from Microsoft if it is not already present.

The standalone worker now honors explicit device selections. Use `auto` or Metal for MLX on Apple Silicon rather than a legacy CUDA placeholder. See [Portable engines](docs/portable-engines.md) for platform scope and [Worker protocol](docs/worker-protocol.md) for compatibility.
