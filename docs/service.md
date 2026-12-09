# Local synthesis service

On Unix, ordinary `spqx say` reuses one private prepared synthesis session. The
same model, precision, sampling, conditioning, audio chunks and output processing
are used as the cold path. No generated speech is cached. Voice/model/runtime
changes invalidate prepared state; no cross-engine conversion is implied.

```sh
spqx say "Hello." --voice my-voice
spqx say "Cold comparison." --voice my-voice --cold
spqx service status --json
spqx service start
spqx service run                 # foreground; useful to a supervisor
spqx service restart
spqx service stop                # cancels active synthesis, releases the model
```

`start` is idempotent and does not generate speech or preload a voice. Explicit
`start`/`run` retains a lightweight controller; idle unloads the model and unused
MLX allocations without exiting the controller. An automatically started `say`
worker exits when idle. Only one prepared session is retained, not a model per
voice. `serve` and `spqx-tts-worker` keep their existing binary stdin/stdout API.
Windows retains one-shot `say`; native service transport is not implemented there.

Configuration in the usual `config.toml` (and `spqx config schema`):

```toml
[warm]
enabled = true
idle_seconds = 300
timeout_seconds = 600

[service]
supervisor = "standalone"
```

`warm.enabled=false` disables automatic reuse; `--cold` bypasses it per call.
The idle timeout is chosen at service startup; restart after changing it. Status
reports running/busy/stopping, PID, prepared model/voice/backend, persistence,
selected supervisor and process `rss_bytes` (not GPU allocation accounting).
`status` never starts a worker or loads a model. A private control socket remains
responsive while synthesis is running. Disconnecting a `say` client cancels only
its utterance. Failed or partially streamed requests are never automatically
replayed; the next request can recover with fresh prepared state.

State and sockets live under the XDG state directory in `spqx/warm`, with
owner-only access. Runtime upgrades stop the old worker before replacement.
Model integrity verification still runs on a real model acquisition/cache miss;
a hit reuses already prepared state rather than weakening verification. The
client retains normal interactive download progress. Ordinary reference audio
content and frozen numeric conditioning participate in cache identity. User
registries, source recordings and models are not rewritten by reuse.

## Optional dpty integration

Standalone operation does not require dpty. To opt in, register a **dedicated,
SPQX-owned** recipe with the existing dpty daemon/catalog, then configure:

```toml
[service]
supervisor = "dpty"
dpty_program = "dpty"
dpty_recipe = "tts/spqx-cli"
dpty_recipe_file = "/path/to/the/owned/registered/recipe.toml"
```

The recipe must launch this installed executable with `service run
--managed-by-dpty`, use `lifecycle.supervisor="dpty"` (direct execution, not
platform init), and contain `record.tags=["spqx-service"]`. Carry the chosen
`SPQX_CONFIG`/XDG environment explicitly if the daemon differs from the caller.
Declare the actual engine/model memory envelope and validate it on the target
machine with `dpty recipe validate`. Keep a private mutable recipe outside shared
reviewed source, registered in the catalog as appropriate; do not point the
adapter at an unrelated or shared recipe.

```sh
spqx service enable             # set this recipe's resume policy; request start
spqx service disable            # disable resume; do NOT stop an active instance
spqx service start              # request this recipe if not already ready
spqx service restart            # recipe-scoped dpty restart request
spqx service stop               # park/withdraw only this recipe, then await exit
```

`enable`/`disable` are explicit authorization to edit **only that dedicated
recipe's `lifecycle.resume` policy and increment its revision**. Other content and
comments are retained; a refused start rolls the recipe back. Disable leaves
active work, failure-recovery policy and already submitted manual start intent
alone; use `stop` to withdraw queued work or stop a process. Enable refuses to
silently take over a running standalone worker: stop it first.

The adapter invokes only recipe-scoped `request`, `stop` and `restart`, preserving
caller environment/provenance. It never changes the shared loadout, installs or
restarts dpty, creates launchd units, evicts unrelated work or releases leases.
Missing dpty/configuration and rejected placement fail visibly, not via a silent
standalone fallback. A submitted start/restart is **not** proof of readiness;
status identifies unconfirmed local start intent and the live socket is the
readiness check. Repeated pending starts do not enqueue duplicate requests.
After external cancellation/failure, an explicit `restart` refreshes the intent.

The adapter has model-free fake-dpty tests; actual deployment requires separate
recipe/daemon/resource qualification. Merely choosing this option grants no
broader machine authority. Boot behavior depends on an existing running dpty
supervisor; SPQX does not install platform boot services.

## Timing and proof

`say --json` retains engine `ttfa_ms`/`wall_s` and adds `cache_hit`,
`model_resolve_ms`, `prepare_ms` and `request_ttfa_ms`. Request TTFA starts when the
CLI enters synthesis, after config/reference resolution and player setup, and
ends at its first PCM callback; it is not physical audible latency. Use external
process timing for full launch overhead and separate first cold, first resident
request and cache hits. JSON and PCM outputs remain free of progress chatter.

Model-free tests exercise exact f32 transport, input invalidation, malformed and
oversize messages, serial concurrent clients, cancellation/recovery, idle
unloading, no-spawn status, explicit lifecycle, recipe scope, rollback and caller
provenance. Native checks must additionally compare deterministic cold/warm PCM
and recovery. EOS and successful transport alone do not establish transcription
accuracy or perceived voice quality. No speculative precision/kernel/sampling
changes are included; further math optimizations need their own measured target
and correctness gate.

### Explicit native f32 regression

`warm::tests_native::admitted_native_cold_and_resident_f32_are_exact` is ignored
by default. With fresh compute admission and the matching native test binary /
metallib, supply `SPQX_WARM_CONFIG`, `SPQX_WARM_REGISTRY`, `SPQX_WARM_VOICE`,
`SPQX_WARM_REFERENCE`, `SPQX_WARM_LANGUAGE`, `SPQX_WARM_TEXT` and
`SPQX_WARM_TEXT2`, then run it with `--ignored --exact` and `--test-threads=1`.
It refuses downloads, uses the supplied sampling config and seed 4242, compares
raw f32 bits for cold/first/three cache hits, changes text, then returns to the
original text. Native initialization and model work stay on one owner thread;
the control and client threads perform no MLX operations.

On 2026-11-05 this passed for MLX 6-bit and GGML Q8 CPU on Apple Silicon, with
one saved full-ICL voice per backend and two German texts. Separate native CLI
checks passed byte-identical WAV recovery after client disconnect and idle
unload, persistent/idempotent start, responsive busy stop and no partial WAV on
cancellation. These are narrow local gates, not all-voice/device qualification,
actual dpty deployment proof or validation of the pre-existing ending defects.
