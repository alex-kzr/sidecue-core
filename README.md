# SideCue Core

Rust library for [SideCue](https://github.com/alex-kzr/sidecue). It owns validated IPC models, transcript revisions, immutable selection snapshots, prompt templates and local SQLite storage. Capture devices, network STT, credentials and subprocesses belong to the desktop repository.

Builds require the sibling `../dictionaries` checkout for embedded JSON packs, historical snapshots and training scenes.

## Verification

Run Cargo commands sequentially on Windows; this repository owns its own `target` directory.

```powershell
cargo fmt --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --locked
```

If the restricted Windows environment cannot link temporary files in the default Temp directory, use a project-local temporary directory for that command:

```powershell
New-Item -ItemType Directory -Force target/tmp | Out-Null
$env:TMP = Join-Path (Get-Location) 'target/tmp'
$env:TEMP = $env:TMP
cargo test --locked
```

## API and invariants

All domain models use serde camelCase. `SourceType` is `microphone` or `system`; transcript state is `partial`, `stable` or `final`. All fallible operations return `Result<T, CoreError>`; production code uses no unwrap/expect or unsafe code.

`TranscriptAggregator::apply(TranscriptHypothesis)` assigns an ID from session/source/type/connection epoch/audio start. A changed hypothesis replaces the same row with an increasing revision. Consecutive matching words are exposed as `stablePrefix`; the whole row becomes stable only when all its words match. Provider finality remains authoritative. Duplicate stable/final updates do not emit revisions, late partial/stable events cannot overwrite final rows, and newer final corrections can be retained while the row remains in the live window. After row eviction, a bounded source/audio watermark rejects old events rather than resurrecting their IDs at revision one. Microphone and system rows remain separate and are displayed in audio-time/source order.

`create_snapshot_at_revisions(session_id, text, segment_ids, expected_revisions, context_window_seconds)` is the UI boundary. Pass the exact selected text and the DOM revisions. IDs/revisions/session membership are checked in Rust, and selected original states determine `provisional`. Superseded revisions are bounded to 2,048 entries / 8 MiB. Unavailable revisions produce an explicit error requiring a new selection. The convenience `create_snapshot` uses the current revisions and is suitable for synchronous callers. Exact selection text, including whitespace, is never reconstructed from whole transcript rows.

Snapshots freeze surrounding context at creation time. `render_prompt` uses the smaller of the captured and action context windows and honors `includeContext=false`. Placeholder substitution runs once, so placeholder-like speech stays data. Selection/context are quoted JSON strings under a fixed untrusted-conversation policy. These instructions complement the desktop adapter's subprocess sandbox; prompts alone are not a security boundary.

`Store::open(path)` creates a SQLite database in an existing directory; `Store::in_memory()` supports fixtures. A fresh store contains validated default settings and explain/compare actions. It stores final transcript rows, snapshots, settings and action templates. Snapshot writes are immutable: identical retries succeed; changed payloads under the same ID fail. `list_segments(session_id, limit)` returns recent final rows in chronological order; `list_sessions()` supplies history summaries. `delete_session` cascades to transcript rows and snapshots. Retention runs on open/save-settings or explicitly with `purge_expired`, plus indexed batches during writes at most once per minute (up to 1,000 expired segments and 1,000 snapshots per batch); `purge_expired_at` accepts an injected UTC millisecond clock for tests.

Bounds: 100 persisted sessions; 10,000 final rows and 500 snapshots per session; 10,000 volatile transcript rows / 32 MiB estimated allocations; 1,024 source eviction watermarks; 100 actions; 64 KiB selection/row/context text; 256 selected rows; 120-second context distance; 300-second agent timeout; 256 KiB rendered prompt. Retention is 1–365 days, default seven. Capture settings accept 20/40 ms frames (default 20) and 100/200 ms transport packets (default 100); older saved JSON receives both defaults. Endpointing is bounded to 100–2000 ms. Settings contain no API-key field. Raw audio and agent answers are never stored by this crate.

## Meeting names

SQLite schema 8 adds a `meeting_titles` table owned by each archive through a cascading foreign key. Existing database migration first creates a consistent `pre-meeting-titles-v8` backup and preserves transcript, evidence, audio manifest, chat, snapshot and settings payload bytes. Legacy meeting summaries deserialize with an idle, unnamed `title`; startup does not queue historical meetings. `Settings.meetingTitleModel` is an independent optional safe model identifier and does not change chat models.

The desktop calls `finish_meeting` only after successful capture completion and evidence persistence, then `request_meeting_title`. One queued/running request can exist per meeting; repeated automatic attempts do nothing. Jobs freeze at most 16 KiB of current transcript text from up to 96 representative rows in chronological order, including the start, middle and end; job metadata reports sampling/truncation. Audio and snapshots never enter this context. Empty text yields `skipped` without a job. An explicit request can retry a failed/interrupted attempt or name an inactive legacy meeting.

`claim_meeting_title` atomically claims a queued token. Completion requires that same running token and unchanged name revision. Every persisted metadata change increments the independent `stateRevision`, so UI snapshots can reject late queued/running acknowledgements after a failure clears the request token. Name revision stays unchanged while pending or failed. Manual `rename_meeting` uses independent revision CAS, accepts only a nonempty single-line name of at most 120 Unicode characters / 512 UTF-8 bytes, cancels the current token and protects the archive against ordinary provider-only capacity eviction. Late results, stale retries and deleted meetings cannot overwrite or resurrect it. Normal startup marks pending jobs interrupted without resending; catalog mode performs neither recovery nor transmission.

## Integration

Clone [the dictionary repository](https://github.com/alex-kzr/sidecue-dictionaries) as `../dictionaries`. The [desktop client](https://github.com/alex-kzr/sidecue-desktop) resolves this crate as `../../core` from its `src-tauri` directory. This crate requires no recording or network call to run its tests. Bundled SQLite requires a C compiler; Windows validation uses the installed MSVC toolchain. macOS compilation/runtime remains a separate desktop release check.

## Accelerated synthetic stress

`cargo test --locked --test accelerated_soak -- --nocapture --test-threads=1` advances 60 minutes of two-source audio timestamps without recording, networking or sleeps. It exercises 86,400 hypotheses, 14,400 final inputs, six connection epochs per source, row/snapshot eviction and 100 core session clear/delete cycles. It also checks that oversized rows trigger the 32 MiB live allocation budget and that retention writes purge at most 1,000 expired rows per table per minute. The SQLite file is renamed and reopened after `Store` is dropped to verify handle cleanup on Windows.

The Windows result is in `tests/evidence/accelerated-soak.windows.json`: 167.251 seconds wall time, at most 10,000 current rows, 1,580,000 bytes of live text capacity, and 500 retained snapshots. Together with the regular suite, 38 tests and one doctest passed. This does not replace the specification's real wall-clock application/audio/network soak, latency percentiles or recognition-quality benchmarks. SQL row-count eviction currently scans retained history on every final write; debug SQLite builds expose this cost in the stress duration.
