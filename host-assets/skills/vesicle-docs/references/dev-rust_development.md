<!-- Generated from docs/dev/RUST_DEVELOPMENT.md — do not edit. -->

# Rust Development

The experimental root Cargo workspace is separate from the supported TypeScript product. Its crates live under `rust/`; its command is `vesicle-rust-dev`, with `publish = false`. The `2.0.0-dev.1` Cargo version identifies this development artifact, not a published release or a claim of product compatibility. npm, installers and the stable `vesicle` entry continue to use the TypeScript runtime.

## Current Surface

`rust/cli` dispatches `--help` / `-h`, `--version` / `-V`, configuration and environment commands, `assets verify-inventory`, `inspect-session FILE [--head UUID]`, `verify-attachments PROJECT FILE [--head UUID]`, and the candidate recovery fixture described below. No arguments show help. Invalid `config` arguments exit 1 with usage on stderr. Other unsupported commands or extra arguments exit 2. Command-level errors exit 1 and emit a JSON error code and optional source line on stderr. Output-write failures also exit 1.

The inspection command reads a regular UTF-8 JSONL file, bounded to 16 MiB. It accepts an explicit host path, including an absolute path; it is a developer command, not a model-visible path-guarded tool. It does not load host configuration, contact providers, write a session, restore files or run a TS backend. The pure `rust/session` library owns normalization, branch selection and persisted host-state projection; the CLI owns session-file I/O. `rust/attachments` owns bounded, read-only attachment verification. Future TUI consumers must call domain/host interfaces rather than own persistence or permissions.

### Configuration directory

`vesicle-rust-dev config path` prints one user configuration directory. It selects the parent of `VESICLE_PROVIDERS_FILE`, then `VESICLE_CONFIG_DIR`, then `VESICLE_HOST_CONFIG_DIR`, then the `prism-vesicle` directory under `APPDATA` or `XDG_CONFIG_HOME`, then `.config/prism-vesicle` under the host home directory. Empty overrides are ignored. Explicit directory values retain their spelling, and paths need not exist. The command resolves paths from host state without opening configuration or `.env` files. It reports an unavailable home or a non-Unicode path as an error.

Build the development CLI and run `bun scripts/smoke/migration/rust-config.ts` to compare the native and TypeScript commands against isolated directory overrides and a project-local `.env` canary. Pass an optional TypeScript checkout path to use a fixed oracle. CI runs the comparison on Linux and native Windows.

`config show env` reports empty and occupied slots, masks disabled assignments and malformed lines, and shows only the proxy scheme, host and port with a credential marker. `config env-set-empty KEY` refuses to overwrite a nonempty slot. `config env-set-proxy URL` accepts HTTP(S) proxy URLs without credentials. `config env-remove KEY` removes matching assignments and retains unrelated comments and malformed lines. All four commands use the user-level `.env` beside the provider registry. Reads require a UTF-8 regular file of at most 4 MiB.

Rust writers in one configuration directory share an advisory lock. They sync a temporary sibling, check the original contents again, and publish the new file by atomic replacement. A newly created secret file has owner-only permissions on Unix. The native comparison exercises equivalent TypeScript results and CRLF preservation. The Linux lane also injects a size-limit failure during staging and verifies that the original remains byte-for-byte intact.

`config set FILE KEY VALUE` updates the supported permission, preference, quality, settings, and provider fields. `config unset FILE KEY` supports settings and project preferences. `config add-provider`, `config add-model`, `config add-mcp` and their matching removal commands edit validated source blocks. Structured additions accept `--json` and store credentials as references to empty slots in the user `.env`. Multi-file additions stage both replacements before publication. If the public configuration cannot be published after the slot update, the command tries to restore the previous `.env` contents and reports a separate error if restoration fails. Removal preserves credential slots.

`config validate` emits a JSON result for each of the seven supported files on stdout and exits 1 if any file is invalid. The native reader checks MCP server and profile fields and resolves environment references in memory with a shared 4 MiB expansion limit. It reports a server count and bounded error codes along with local shell availability. Validation makes no service requests and starts no shell processes.

`config show <providers|permissions|mcp|quality|settings|preferences>` displays the explicitly selected source file, using its user-level override or the project preference path. The project preferences view rejects links and Windows reparse points in `.vesicle` or the file. The registry reader validates provider fields, profile/transport pairing, model selection and auto-compaction budgets. Resolved configuration borrows a provider profile and model from the registry and supplies the base URL without trailing slashes. It obtains credentials separately, using a matching key from the user `.env` even when that slot is empty, with the process environment as fallback.

### Harness inventory

`vesicle-rust-dev assets verify-inventory DIRECTORY` checks an extracted pack with a `manifest.json` file. Add `--bundled` to check a directory with `harness-manifest.json` and its `assets/` tree. The command validates the manifest shape and binding references, matches regular files against the exact listed inventory, checks all SHA-256 values, and rejects symbolic links and Windows reparse points. The JSON result reports the manifest SHA-256, pack identity, source state, Adapter identity and asset count. Host capability, Engine and Agent semantics are separate checks for activation.

The development reader expects a quiescent source tree and verifies a byte snapshot for its callers. It bounds a manifest to 4 MiB, each asset to 64 MiB, and the total verified assets to 256 MiB. Run `bun scripts/smoke/migration/rust-harness-inventory.ts` after building the native CLI to check the bundled and extracted layouts, hash corruption, unlisted or missing files, undeclared bindings, duplicate keys, and redirected paths.

### Offline Harness lifecycle

`assets verify DIRECTORY` checks an extracted pack's inventory, capabilities, Engine and Agent profiles, Driver and Adapter contracts, quality rules, and static prompt ledger. The development host bounds regular expression validation and checks Rule Pack artifact digests, preprocessing, schema identifiers, matcher types and projection counts. `assets install DIRECTORY` stages a snapshot in the user pack store, verifies the staged copy and publishes the directory without replacing an installed version. `assets use ID@VERSION` verifies the installed pack and atomically records its identity in `.vesicle/assets.lock.json`. `assets status` shows the configured layers and the active baseline. `assets rollback` removes the project lock and selects the bundled baseline. Native activation and rollback share a project writer lock.

Asset lookup checks the project override, user override, selected baseline and eligible host extensions in that order. `assets materialize assets/PATH` copies an effective logical file or subtree into a project override. `assets init` initializes the complete effective tree. Add `--global` to create a user override. Existing destinations are preserved. Build the CLI and run `bun scripts/smoke/migration/rust-harness-lifecycle.ts` to compare the offline lifecycle and lock identity with TypeScript and exercise sparse overrides and invalid packs.

### CLI diagnostics

`vesicle-rust-dev doctor` inspects local configuration, credential presence, shell availability, and the selected Harness and asset layers. URL diagnostics include only the origin and a credential marker. Doctor reports problems without opening provider or MCP connections. Use `config validate` for a machine-readable failure status.

`prompt dump --engine ID` previews the composed system prompt for a new session. `prompt shape --engine ID` reports its sections, logical sources, lengths, static budget, and declared tool and workflow surface without displaying prompt or instruction bodies. Both use the selected Harness, sparse overlays, Persistent Instructions on disk, Skill routing metadata, and bounded project state. Preview allows up to 256 prompt sections and 4 MiB of section data. A redirected or unreadable Skill disable list withholds that scope's affected entries. Preview resolves local tool declarations. MCP-negotiated tool schemas and existing session state are separate runtime inputs.

`config discover-models PROVIDER` explicitly sends one authenticated OpenAI-compatible model-list request using the selected user's provider configuration. It rejects redirects, limits the decoded response to one megabyte, and uses a twelve-second deadline. The command returns model IDs without writing the registry. After building the development CLI, run `bun scripts/smoke/migration/rust-cli-diagnostics.ts` for full prompt output comparisons, redacted doctor fields, and discovery against a synthetic loopback endpoint.

### Supported inspection subset

The JSON result has `schemaVersion: 1`, `mode: "read-only-inspection"`, all normalized `records`, `activeBranch`, `hostPreferences`, additive `hostState`, and `attachmentsVerified: false`. Missing legacy UUIDs become `<sessionId>:legacy:<record-index>`; missing parents follow the preceding record. Candidate markers must point to a content leaf and name its nearest owning user turn. Explicit `--head` selects that record's ancestor chain; the default follows the physical tail. Host engine/provider/model/reasoning/permission preferences instead follow the full physical order, including records outside the selected branch. Reading a recorded permission mode never activates it.

Untagged system/user/assistant records and the system kinds `candidate-selection`, `provider-switch`, `engine-switch`, `thinking-switch`, `reasoning-switch`, `permission-mode-switch`, `session-migration`, and `skill-catalog` are supported. Metadata and opaque JSON values are preserved. Provider-state envelopes receive version/owner/size/depth validation without interpreting their payload. In `inspect-session`, attachment references are retained as metadata; bytes, hashes, availability and file manifests are **not** validated or materialized. Use the explicit verification command below to check attachment-store bytes. This output is a record inspection, not provider-ready history or permission to resume.

Tool-result records and metadata containing tool calls fail explicitly, so unfinished interactions cannot be mistaken for a supported history. Other kinds (including compaction, pending interactions and candidate file snapshots) also fail explicitly. Malformed records, mixed session identities, duplicate IDs, missing/forward parents and cycles are rejected, including on unselected branches. This prototype's backward-link and 16 MiB restrictions are explicit inspection limits, not a claim of full stable-version compatibility. Original files are never rewritten. Full semantic recovery, other adjacent-data verification and append-only continuation remain separate work.

### Persisted migration identity and Skill state

`hostState` extends the existing `hostPreferences` with the effective persisted `harness` and last valid `skillCatalogSnapshot`. The initial system identity is the fallback; the last valid required `session-migration` envelope in physical order rebinds it, even when `--head` selects an older branch. Identity fields follow the TS persisted patterns; malformed required identity/migration data fails the entire inspection. The archive path is metadata only and is never opened. Invalid optional Skill snapshots are ignored, retaining the last valid snapshot as the TS projector does. Raw records retain both valid and invalid optional metadata unchanged. This does not validate installed Harness files, resolve Skill bodies, activate Skills or perform a migration transaction.

### Explicit attachment integrity verification

`verify-attachments PROJECT FILE [--head UUID]` performs the same inspection, then checks `metadata.images` across **all physical records**, including inactive branches. It accepts only canonical `.vesicle/attachments/<sha256>.<extension>` references, validates declared size, SHA-256 and the PNG/JPEG/GIF/WebP signature, and rejects inline image data. Missing, changed or malformed references produce an error and no success document. A successful result sets `attachmentsVerified: true` and adds `attachmentVerification` counts for references, unique files and verified bytes; an empty reference set reports zero. It does not emit image bytes, create base64 provider messages, inspect arbitrary opaque provider payloads, or verify other adjacent file manifests.

Verification allows at most 1024 references, 20 MiB per file and 100 MiB of unique verified bytes. Reads are bounded and duplicate references share one file check. Components beneath the explicitly selected project root reject symlinks and Windows reparse points (including junctions); canonical containment is checked as well. The selected root itself may be resolved from a user-supplied path. This is an inspection of a quiescent local store, **not** an atomic filesystem capability against concurrent directory replacement, a model-tool path guard, or permission to restore files. Future model-visible access must use the owning tool/path-guard boundary.

## Candidate Recovery Fixture

`vesicle-rust-dev restore-candidate SOURCE FIXTURE_COPY HEAD [--stage-only]` reads the TS `fixture.jsonl` transcript, checks the two candidate branches and their paired write calls, and verifies both attachment stores and the source backups. It supports the synthetic corpus format with one manifest-controlled artifact at `workspace/candidate.txt`. Each candidate root is an assistant record directly under its file-history snapshot. Supply a separate, quiescent copy of the complete source project. The tool refuses a linked or mismatched project component, damaged attachments, unknown manifest shapes and changed destination bytes. On Unix it verifies the artifact's permission bits and applies mode-only restores. The fixture requires owner-readable modes for retry verification.

The probe locks the destination, syncs temporary files before publishing a pending record and the staged artifact, then replaces the destination note. It commits the selected leaf in `.vesicle/candidate-recovery.json`. The original transcript bytes are preserved in both trees. An interrupted invocation can retry the same target when the pending record and artifact match. `--stage-only` emits a failure before publication so the smoke can stop there and exercise a separate process retry. The smoke also exercises the state between the artifact rename and the final commit. This fixture covers one switch and process interruption. General in-place session continuation, concurrent non-probe editing and power-loss repair remain outside its scope. An interrupted write may leave a uniquely named scratch sibling in the fixture.

Run `bun scripts/smoke/migration/rust-recovery.ts` after building `vesicle-rust-dev`. The lane combines the synthetic candidate file-history and attachment inputs and checks the original trees and both sides of the staged commit.

## Build And Verification

Install [rustup](https://rust-lang.github.io/rustup/installation/index.html), then run from the repository root:

```sh
rustup toolchain install 1.96.1 --profile minimal --component rustfmt --component clippy
cargo run --locked -p vesicle-cli --bin vesicle-rust-dev -- --help
bun scripts/check/rust-workspace.ts
```

`rust-toolchain.toml` pins Rust 1.96.1, already exercised by the repository's compiler-routing checks; it is the only toolchain claimed as verified for this workspace. `rust-version` declares the same requirement. Future dependency choices may require an explicitly reviewed update; no claim is made that this is the latest Rust release. The [official distribution manifest](https://static.rust-lang.org/dist/channel-rust-1.96.1.toml) identifies the toolchain. The root [Cargo workspace](https://doc.rust-lang.org/cargo/reference/workspaces.html) shares a lockfile and `target/` output directory, with edition 2024 and explicit resolver 3.

The verification script selects the pinned compiler explicitly and rejects tracked manifests outside the workspace. It runs locked metadata, formatting, Clippy with warnings denied, and all workspace targets' tests. Stage new workspace inputs before running the script, because applicability is derived from Git's tracked files. CI installs the pin and runs this same command on Linux and native Windows. Integration tests start the compiled executable, check its development identity, and reject unsupported workflow attempts. The additional `bun scripts/smoke/migration/rust-session.ts` lane compares normalized records and selected branches with the existing TS functions using the synthetic corpus, exercises errors through the native CLI, and checks that the original corpus tree remains unchanged. It runs on both native CI platforms. `bun scripts/smoke/migration/rust-attachments.ts` additionally exercises actual size/hash/media errors, aggregate/reference limits, unchanged input files and native directory-link rejection; Windows uses an actual junction. Unix file-symlink checks are reported separately and are not claimed as Windows evidence. CI retains debug binaries as development artifacts only.

The session library uses [serde_json 1.0.154](https://docs.rs/serde_json/1.0.154/serde_json/) with `arbitrary_precision` to avoid rounding opaque JSON numbers. Containers are decoded through borrowed `raw_value` children so literal object keys cannot collide with serde's private numeric tag; nesting is bounded below 128 levels. The attachment verifier uses [RustCrypto sha2 0.11.1](https://docs.rs/sha2/0.11.1/sha2/) for streaming SHA-256. Direct versions are pinned in the workspace and transitive versions/checksums in `Cargo.lock`; the session inspector and attachment verifier introduce no TUI, network or provider SDK dependency.

These checks establish a usable build, command-entry boundary and the documented read-only inspection subset. They do not establish provider streaming, history compatibility, general candidate restoration, terminal editing, native Windows filesystem/process behavior, performance or release readiness. Those require their own implementations and observable acceptance evidence.

## MCP SDK Probe

A separate development executable and deterministic/live lanes test the official Rust SDK against both MCP protocol eras. See [`RUST_MCP_PROBE.md`](./RUST_MCP_PROBE.md) for protocol oracles, credential handling, limits and unimplemented product integration. It does not add MCP execution to the session inspector.

## Provider Stream Probe

Run `bun scripts/smoke/migration/rust-provider.ts` from the repository root. The smoke starts an ephemeral HTTP server and launches the Cargo-built `vesicle-provider-probe LOOPBACK_PORT` once per scenario. The binary sends the synthetic note-writing request from the TS migration fixture to `127.0.0.1`. The request has an eight-second deadline, a 256 KiB limit on bytes consumed through the SSE terminal event and no retries, redirects, proxy or credentials.

The supported stream has one choice with index zero. A text response finishes with `stop`. A function response supplies one indexed `write_file` proposal with a nonblank, control-free ID of at most 512 UTF-8 bytes and JSON object arguments, and finishes with `tool_calls`. The probe retains deltas in memory until it receives `[DONE]`, then prints the completed result as JSON. The smoke compares successful responses with the TS Chat Completions reader. It also checks empty stdout and a failing exit for interrupted streams, malformed arguments, provider errors and oversized streams. The stricter rejection of malformed arguments is local to this probe. Product-level pairing of a failed call with its tool result belongs to the host.

## Headless Tool Loop

Run `bun scripts/smoke/migration/rust-tool-loop.ts` to exercise the S0 note-writing fixture across separate native processes. The loop uses a fresh private project directory on a filesystem that supports hard links. The original one-argument probe still returns the proposed call directly.

| Native probe invocation | Observable result |
|---|---|
| `start PORT NEW_PROJECT` | Creates the project, sends the synthetic prompt and journals the completed call. Prints the proposed ID, name and arguments for inspection. |
| `decide PROJECT CALL_ID allow\|deny` | Consumes one decision for the pending ID. Approval publishes the requested bytes at the single allowed path, `workspace/note.txt`, in a newly created workspace. Denial records a failed tool result. |
| `resume PORT PROJECT` | Loads the paired call and result from disk, continues the loopback conversation, then journals the final text. Subsequent invocations return the saved reply without another request. |

The headless host records each event in a private append-only `probe-session.jsonl` (4 MiB limit) and syncs it before the next operation. The fixture lock serializes cooperating processes. Fresh directory creation rejects existing workspaces, including links and junctions. Staging and create-only publication prevent a partial write from appearing at the destination. The fixture assumes its owner controls the project tree throughout the run.

A retry after an interrupted write decision or an uncertain provider continuation preserves the journal for inspection and refuses to repeat the effect. The smoke observes the journal and artifact at the second HTTP request, exercises denial, wrong IDs, pre-terminal EOF, a path escape, a redirected workspace, concurrent resume, and failed continuation. This fixture uses its own journal format. A product runtime also needs production session compatibility, general filesystem dispatch and a way to repair indeterminate operations.

### Bundled ETL entry

`start-etl PORT NEW_PROJECT PROMPT` takes a UTF-8 prompt up to 8 KiB. It verifies the embedded ETL profile and linked prompt sections against their hashes in the bundled manifest. The profile is decoded with pinned [serde-saphyr 2.2.0](https://docs.rs/serde-saphyr/2.2.0/serde_saphyr/). The schema gates the probe to the bundled ETL subset. The profile admits `write_file` and supplies the allowed `request_confirmation` gate IDs. The journal stores the Harness ID, version, manifest hash and Engine ID for subsequent decisions and continuation.

Use `allow` or `deny` for the write permission. Use `confirm` or `reject` for a declared workflow stop gate. The headless probe settles one proposal per fixture and includes the matching tool result on a text-only continuation request. Run `bun scripts/smoke/migration/rust-harness.ts` to check these paths and rejection of undeclared gates.


### WebSocket terminal boundary

Run `bun scripts/smoke/migration/rust-websocket.ts` to drive a Responses-shaped loopback WebSocket using pinned [tokio-tungstenite 0.29.0](https://docs.rs/tokio-tungstenite/0.29.0/tokio_tungstenite/). The Rust `start-ws PORT NEW_PROJECT` fixture receives a single indexed function call. It checks the assembled arguments, completed item and terminal response as one attempt. Only an agreeing terminal response creates an actionable proposal. The native smoke checks disconnects during arguments and after item completion, terminal mismatch, process cancellation during a partial response, and approval of a terminally committed write. The fixture records its own start kind and has a single-round scope.

### Bounded real provider acceptance

`bun --no-env-file scripts/probe/rust-provider-live.ts` selects the existing `deepseek` Chat Completions profile and `deepseek-v4-flash` from user configuration. The development launcher builds the pinned Rust binary. It clears inherited copies of the selected credential from child environments and sends it to the binary through stdin. The acceptance report retains the binary and source identities, exit results and synthetic artifact hash. Rust owns the request, stream, tool decision and journal continuation. The direct HTTPS fixture accepts the official DeepSeek endpoint and disables redirects, retries and proxy use. The lane selects non-thinking output. See the [DeepSeek thinking configuration](https://api-docs.deepseek.com/guides/thinking_mode/).

The launcher reserves two generations in the primary Git working tree before making its first request. Each generation has a 25-second timeout and a 256-token output limit. A run validates the exact synthetic write arguments before issuing approval and checks the written bytes before entering the second round. A final process rereads the completed reply from the journal. An incomplete or interrupted reservation remains recorded for review. The lane is run explicitly outside CI.

## Terminal Editor Probe

Run `cargo run --locked -p vesicle-terminal-probe -- zh-CN` in a terminal. The prototype renders a fixed Markdown stream and a multiline draft in one 80-column-compatible alternate screen. It keeps lone tildes literal and strikes doubled delimiter pairs, handles bracketed paste on Unix, and serializes drawing and input handling in one terminal event loop. Esc stops further output, PageUp/PageDown scroll the transcript, Ctrl+Z undoes a draft edit. Ctrl+S restores normal terminal mode and preserves the draft until Enter reopens it. Ctrl+Q restores terminal mode on exit.

The experiment pins [Ratatui 0.30.2](https://docs.rs/ratatui/0.30.2/ratatui/), [ratatui-textarea 0.9.5](https://docs.rs/ratatui-textarea/0.9.5/ratatui_textarea/), [Crossterm 0.29.0](https://docs.rs/crossterm/0.29.0/crossterm/), and [pulldown-cmark 0.13.6](https://docs.rs/pulldown-cmark/0.13.6/pulldown_cmark/). The editor uses visual-row navigation from the wrapping widget and handles deletion and lateral movement at Unicode grapheme boundaries. The host labels use typed keys with parameters, number-sensitive English forms, Simplified Chinese labels, and English fallback. The localized diagnostic is a host message and the transcript sample stays as authored.

The Linux PTY smoke checks a native 80-column launch, Unicode bracketed paste while output streams, resizing, cancellation and recovery of the original terminal modes. Rust tests check wrapped-row movement at two widths, whole-grapheme deletion and undo, strict tilde rendering and locale fallback. Windows uses the same compile and unit lane plus native executable launch. The ConPTY smoke uses [pywinpty 3.1.2](https://github.com/andfoy/pywinpty/tree/v3.1.2) to send a key, undo it and exit through the editor loop. Human observation of Chinese IME and rendering stays in the S1 boundary package. Crossterm 0.29 has no Windows bracketed-paste event lane. The upstream editor counts some joined emoji too wide at wrapping boundaries, which remains an editor selection risk.

The H1 decision packet runs the provider executable against a local fixture. Run `bun scripts/smoke/migration/rust-h1.ts PATH_TO_PROVIDER_PROBE` to exercise the permission decision and workflow gate across process restarts. CI drives those decisions with `--automated`. The Windows operator's Chinese input method and terminal observations remain in the human observation lane.

The Windows-only `--windows-process-probe` uses [process-wrap 10.0.1](https://docs.rs/process-wrap/10.0.1/process_wrap/tokio/) to launch a synthetic parent in a Job Object. Its descendant holds an exclusive file lock before cancellation. The probe terminates the job, waits for exit and acquires the same lock, observing a separate OS effect for descendant termination. The existing Rust CI lane runs the executable on native Windows.
