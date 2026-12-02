# Service test harness

Lua-driven test runtime for Service IO-boundary tests. Lives in ratatoskr's `app` crate; orchestrated by the in-tree `tools/harness` tool, run through `brokkr run`. Remaining harness work is in the root `TODO.md`.

The target cohort is Service tests that start the Service behind an **OS-level IO boundary** - a subprocess - and then wait on boot, dispatch, drain, crash, or framing behaviour. The wall-clock-timeout and child-exit-race failure modes that motivate the harness only apply when there's a real child process to race against.

The libtest cohort that originally lived in `crates/app/tests/service_subprocess.rs` is fully migrated to Lua scripts under `crates/app/tests/service-harness/`.

The `spawn_harness_with_suffix` family in `crates/service/tests/dispatch_in_process.rs` is **not** a migration target. It uses in-memory `tokio::io::duplex` pipes against `service::run_service_with_io` - no subprocess, no PID, no race against the OS scheduler. Wire-level parser tests (malformed JSON, oversized frames, invalid UTF-8) and protocol-level concerns (panicking handler, in-flight semaphore + heartbeat bypass) live there and are simpler to drive as in-process libtest. The boot-failure paths (`boot_sequence_returns_key_load_failure_when_key_file_is_missing`, `boot_sequence_returns_migration_failure_when_db_is_corrupt`) follow the same pattern.

## Motivation

Four failure modes break Service IO-boundary testing under a plain `#[tokio::test]` shape.

**Wall-clock timeouts inside the test race the implementation's own ceilings.** A 1 s `health.ping` timeout in libtest races the Service's own 5 s timeout, the spawn-side `request_or_observe_child_exit` 50 ms poll, the OS scheduler, and the disk during a hot migration. Running a flaky shape 200 times averages noise rather than eliminating it.

**Failure destroys diagnostic state.** `DataDirGuard::Drop` and `TestDataDir::Drop` clean up the test's app-data directory unconditionally, including on failure. SQLite WAL state, the lockfile, the key file, the `clean_shutdown` sentinel are all gone the moment the test fails. No `/proc` snapshot, no preserved frame log, no preserved Service stderr. Re-running with `dbg!` calls is the only path forward, and the bug may not reproduce.

**`kill_on_drop(false)` orphans the Service when the test itself is killed.** `PR_SET_PDEATHSIG` and Windows Job Objects handle real parent-death cleanly, but a libtest timeout or `Ctrl-C` is not real parent-death from the Service's perspective.

**The cohort facing this problem is large.** Phase 8 named ~15+ similarly-shaped real-subprocess tests planned across Phases 2-7. The `spawn_harness_with_suffix` cohort in `dispatch_in_process.rs` was in the same danger zone. Phase 8's planning notes put it directly: "building T1 against today's framework would mean rebuilding it once Phase 8's work lands."

The harness fixes these by making waits deterministic by construction and by preserving a self-contained artefact directory on failure.

## Three pieces

The harness used to be orchestrated by project-specific brokkr commands. Those are retired; every piece is now ratatoskr's, and brokkr contributes only generic commands (`run`, `bench`, `results`):

1. **The runtime** - `ratatoskr --test-harness SCRIPT`, in `app`'s harness module (`crates/app/src/harness/`). The dellingr Lua VM, the `ServiceClient` userdata, the `harness.*` primitives, the runtime-owned artefact writers, and the saehrimnir mock lifecycle (`mock.rs`).
2. **The tool** - `tools/harness` (package `ratatoskr-harness`, bin `harness`). Script discovery and frontmatter, list tables, single runs, soak (`-N`) and suite runners, per-run artefact dirs, `mock-serve`, and the gate verdicts. A root workspace member that nothing depends on. It never builds: the `service` and `sync` programs in `brokkr.toml` declare the `ratatoskr` peer, which brokkr builds under the `harness` profile and hands over as a launcher in `BROKKR_WITH_EXE` plus the raw snapshot in `BROKKR_WITH_ARTIFACT` (a program under `brokkr run` cannot build itself). The tool spawns the launcher, so the runtime starts with the peer's recorded cargo environment plus whatever the tool set; it passes the snapshot to the runtime as the binary to re-exec for the Service.
3. **The bench** - `[bench.sync]` in `brokkr.toml`, script `tools/benches/sync.lua`. One iteration runs one sync-harness script; brokkr stores the run in its bench store.

```
brokkr run sync foo.lua
    |
    +-- brokkr builds `ratatoskr` (harness profile), then the tool
    +-- tool allocates target/harness-runs/sync/<test>/run-N/
    +-- tool spawns: <BROKKR_WITH_EXE> --test-harness foo.lua   (launcher; own process group)
    |       env: RATATOSKR_HARNESS_ARTEFACT_DIR=<run dir>
    |            RATATOSKR_HARNESS_BINARY=<BROKKR_WITH_ARTIFACT>
    |            RATATOSKR_HARNESS_MOCK_BINARY / _FIXTURES_DIR   (fixture scripts only)
    +-- runtime starts saehrimnir for `-- fixture:`, exports RATATOSKR_TEST_*_ENDPOINT,
    |   runs the script, tears the mock down
    +-- tool preserves the run dir on failure / non-zero exit
```

Why the mock moved into the runtime: a brokkr script bench runs one child at a time and waits for it, so nothing outside the harness binary could keep saehrimnir alive beside it. Putting the lifecycle in the runtime gives the tool and the bench one code path.

## Dependency direction

**No source-level deps across the brokkr boundary.** Ratatoskr does not depend on brokkr and brokkr does not depend on ratatoskr; the contract is argv, env vars, exit status, files, and `brokkr results UUID --json` (`brokkr man results json`, schema `brokkr-results-run`). `tools/harness/src/gate/results_json.rs` is the only file that parses that document; it refuses a version it does not know.

Inside ratatoskr, the tool and the app do not depend on each other either: the tool reaches the runtime only by spawning the binary. The few pieces both need (fixture resolution, the readiness-sentinel parse, the endpoint registry) are deliberately duplicated in `crates/app/src/harness/mock.rs` and `tools/harness/src/protocol.rs` to keep the two crate graphs separate.

The harness needs `ServiceClient`'s typed classification (boot exit codes, `ClientError` variants, `SchemaVersionChanged { was, now }`, generation-tag tracking on notifications) - hundreds of lines of stateful protocol logic. Hosting the VM in `app` keeps the protocol logic where the protocol is.

`ServiceClient` stays in `app`. A slim `crates/service-client` carve-out is a compile-time-hygiene refactor, not a correctness requirement; revisit only if a second crate genuinely needs the client API or compile-time profiling shows pressure.

## Contract surface

**What the runtime reads** (unset and empty are the same):

- Argv: `ratatoskr --test-harness <script.lua>`.
- `RATATOSKR_HARNESS_ARTEFACT_DIR` - the per-run artefact directory. Falls back to `BROKKR_HARNESS_ARTEFACT_DIR`, then `target/service-harness-PID`.
- `RATATOSKR_HARNESS_BINARY` - the exact `ratatoskr` binary to re-exec as the Service; the tool sets it to brokkr's raw peer snapshot. Falls back to `RATATOSKR_HARNESS_BIN_DIR` (a directory holding `ratatoskr`; no longer set by the tool), then `BROKKR_TEST_BIN_DIR` (which `brokkr test` still sets), then `current_exe()` - which is what a bench gets, since its child runs a snapshot copy. The parent-death test helper is a hidden mode of that same binary (`ratatoskr --parent-death-helper <service_binary> <data_dir>`), not a separate sibling executable, so the capability cannot go missing when no separate helper bin is built.
- `RATATOSKR_HARNESS_MOCK_BINARY` and `RATATOSKR_HARNESS_FIXTURES_DIR` - when the first is set and the script declares `-- fixture: NAME`, the runtime starts saehrimnir before any thread exists: `--fixture PATH --readiness-file ARTEFACT/mock/readiness`, stderr to `ARTEFACT/mock/stderr.log`, readiness polled every 50 ms for up to 10 s. It then exports `RATATOSKR_TEST_*_ENDPOINT` into its own environment, so the Service child inherits them, and tears the mock down on every exit path (SIGTERM to its process group, 1.5 s, SIGKILL). On Linux the mock also gets `PR_SET_PDEATHSIG`, so a killed harness cannot orphan it. Without the mock binary variable a fixture is ignored, as it always was.
- `RATATOSKR_HARNESS_SUMMARY_FILE` - also write the script's `write_summary()` object here, or `{}` if it never called it. Always written when set.
- `RATATOSKR_HARNESS_RESULT_FILE` - always written when set: `{"success", "error", "marker_span_ms", "wall_ms"}`. `marker_span_ms` follows brokkr's old sync-bench rule: the last `SYNC_START` to the first `SYNC_END` after it, `null` when there is no such pair.
- `BROKKR_MARKER_FIFO` - when set (a bench sets it), `harness.marker` writes there too.

The last two file variables exist for the bench, which can read files only through handles it created beforehand.

**What it returns:** exit code zero on pass, non-zero on failure. There is no other out-of-band signal - no JSON stdout protocol, no shared memory, no inotify on the artefact dir.

**Who writes what in a run dir:** the tool writes `run.toml`, the copied script, `binary-stdout.log`, `binary-stderr.log` (written live, so a hung run stays inspectable) and `spawn-error.txt` on spawn failure. The runtime writes `frames.jsonl`, `events.jsonl`, `steps.jsonl`, `data-dir/`, `service.stderr`, `runtime-outcome.json`, the Service `/proc` snapshots, `summary.json` and `mock/`.

## Determinism rule

Every wait has the shape:

```
wait(condition) until (condition_satisfied
                     | child_terminated
                     | declared_backstop_expires)
```

The first transition wins. The harness records which one fired in the test trace. Tests assert on the transition that should have fired; failure messages name the transition that actually did. Wall-clock must never become the primary signal - child-exit observation is.

Backstops are still wall-clock - the harness can't escape physical time entirely - but they are explicit, named, generous, and only fire when a determinism bug elsewhere leaves the runtime with nothing else to wait on. A safety-backstop firing names a test-design or implementation-determinism bug, not a flake. Absence assertions (`expect_quiet`) use a separate observation-window verdict where the window expiring without the predicate firing is success.

## Test scripts and the Lua API

Tests are Lua scripts under `crates/app/tests/service-harness/` (and `crates/app/tests/sync-harness/` for provider sync coverage). The VM is `dellingr` (pure Rust, no FFI, no system Lua dep). Adding a test means adding a `.lua` file; no tool rebuild, and no harness-module rebuild unless the new test exercises a Lua API surface that does not yet exist.

`graph-reaction-refresh.lua` uses the test-only `test.graph_aux_pass` request
(params: `account_id`, `cycle`, `initial_sync_completed`) to seed the
`graph_sync_cycle` settings counter through the same write path production
uses, then drive exactly one resident auxiliary pass synchronously, acking on
completion. That is what makes the every-fifth-cycle reaction refresh drivable
at all: the production loop is a 5s-then-300s wall-clock timer that sync kicks
never invoke, so without the affordance the gate would be a sleep race.

Why dellingr: pure Rust, no system Lua dep; `HostCallbacks` redirects `print()` to per-test capture and hooks errors for the failure dump; `RustFunc` exposes `ServiceClient` methods directly as userdata; variable capture, loops, and conditionals come from the language. Dellingr's per-opcode cost accounting is **not** used for runaway-script abort - `while true do end` is free by design, so wall-clock is the right mechanism. Scripts may set frontmatter `-- ceiling: 60s`; omitted scripts use a sane default.

Coverage claims live in the same initial frontmatter comment block. Use one line per contract ID:

```
-- @covers: architecture.folder_vs_label_semantics_are_explicit
```

The current coverage parser accepts repeated `-- @covers: id` lines, validates the ID grammar, and reports missing or unknown claims. It is read-only for now: missing claims are not harness-loader errors until a pilot area has been backfilled and strict mode is enabled for that area.

The `harness` global exposes:

- spawn helpers (`spawn`, `spawn_with_events`, `data_dir`),
- process primitives (`kill`, `pid_is_alive`, `sleep`, `now_ms`),
- assertions (`assert`, `assert_eq`, `same_client`, `expect_quiet`),
- filesystem helpers (`path_exists`, `dir_has_prefix`, `read_json`, `read_text`, `read_base64`, `write_text`),
- HTTP helpers (`http`, `http_get`, `http_post_json`, `http_delete`, `http_json`, `join_url`),
- env access (`env`, `protocol_version`),
- benchmarking helpers (`marker`, `write_summary`, `mock_requests`, `clear_mock_requests`, `request_count`, `request_count_prefix`, `snapshot_state`, `latency`, `set_latency`),
- large-payload helpers (`stage_attachment`, `repeat_byte`).

Client tables expose `request`, `request_async`, `shutdown`, `child_pid`, `current_generation`, `drop`, `notify`, `start_sync`, `start_calendar_sync`, `execute_calendar_plan`. Event streams expose `events:next(timeout_seconds)`. Async request handles expose `request:await(timeout_seconds)`.

The `request` binding is registry-backed: Rust owns a request/response registry that maps Lua method names and argument tables onto `RequestParams` variants, decodes the typed response, and returns a plain Lua table. Bad method names, malformed argument tables, and mismatched response shapes fail in Rust with a structured harness error. New `RequestParams` variants become script-visible by adding entries to the registry. The harness binding never reimplements `ServiceClient` behaviour - it forwards.

`SpawnEvent` is Lua userdata with three case constructors - `ChildSpawned { client }`, `BootReady { response }`, `Terminal { error }`. `ClientError` is Lua userdata with case-discriminating accessors so scripts can pattern-match without parsing strings.

Notification payloads are the exception to typed request/response decoding: they expose a `serde_json::Value`-backed Lua view for `params` so scripts can filter on `notif.method == "X"`.

Capability backlog (generic `wait_for`, full `NotificationQueue` userdata, sentinel-file watch, parent-death helper bindings, generic `wait_exit`, resource-budget summaries, parsed `frames.jsonl` payloads) is in TODO.md and lands when a future test names coverage those capabilities unblock.

## Stable Service entrypoints (ratatoskr-side contract)

`app --service --app-data-dir <dir>` is the canonical Service subprocess entrypoint. `app --test-harness <script.lua>` is its sibling.

Test-only flags are intentional and unconditionally compiled in (ratatoskr is pre-release; there is no production binary surface to guard):

- fake protocol version (`--test-fake-version=N`),
- fake schema (`--test-fake-schema=N`),
- slow request (`TestSlow { millis }`),
- hang-on-stdin-EOF (`--test-hang-on-stdin-eof`),
- println/framing canary (`TestPrintln { message }`),
- boot-delay (`--test-boot-delay-ms=N`).

Provider mock endpoints are env vars consulted on every provider boot; unset in normal use, set by the harness to redirect traffic to `saehrimnir`-hosted mocks:

```
RATATOSKR_TEST_JMAP_ENDPOINT
RATATOSKR_TEST_IMAP_ENDPOINT
RATATOSKR_TEST_SMTP_ENDPOINT
RATATOSKR_TEST_GRAPH_ENDPOINT
RATATOSKR_TEST_GMAIL_ENDPOINT
RATATOSKR_TEST_CALDAV_ENDPOINT
RATATOSKR_TEST_CARDDAV_ENDPOINT
RATATOSKR_TEST_PEOPLE_ENDPOINT
RATATOSKR_TEST_GCAL_ENDPOINT
```

JMAP endpoints are passed as base URLs and the JMAP client discovers `/.well-known/jmap`; Graph origins map to `/v1.0` and `/beta`; Gmail origins map to `/gmail/v1/users/me`; IMAP and SMTP expect host:port. This lets the runtime pass per-run mock ports without changing persisted account config.

`RATATOSKR_TEST_GRAPH_ENDPOINT` also carries Autodiscover and EWS traffic: `saehrimnir` mounts the POX `/autodiscover/autodiscover.xml` and SOAP `autodiscover.svc` / EWS routes on the same Graph listener in addition to its dedicated EWS listener, and bifrost's Autodiscover / EWS base derives from the Graph api-base override when set, mirroring the existing Gmail / GCAL / People harness-redirect seams. There is no separate EWS env var; a script that needs delegate discovery or public-folder sync reaches both surfaces through the one Graph endpoint.

The sync-harness request surface includes `test.start_sync` / `TestStartSync` (kicks the real Service sync runtime - initial when `accounts.initial_sync_completed = 0`, then delta), `test.query_db_state` / `TestQueryDbState` (returns account, label, thread, message, attachment, calendar, contact, contact-group, credential, and bounded small-row snapshots for assertions), and the calendar-action counterparts. Lua scripts that need the terminal sync result call `client:start_sync({ account_id = ... })`, which routes through `ServiceClient::start_sync` and consumes raw `sync.completed` frames in the waiter map (they are not delivered to `client:notifications()`).

A second sync-harness request family - `test.bifrost_attach` / `test.bifrost_inject_batch` / `test.bifrost_arm_hook` / `test.bifrost_probe` (the `TestBifrost*` requests) - drives the additive bifrost change-stream consumer (`crates/service/src/bifrost/consumer/`) directly, with NO real provider fetch: `bifrost_attach` stands up the engine + consumer over a fixture account and returns a `session_id`, `bifrost_inject_batch` feeds one SYNTHETIC `SyncEvent::Batch` through the real hydrate -> write -> post-persist -> search-flush -> ack pipeline, `bifrost_arm_hook` arms a one-shot stall/crash for the durability gates, and `bifrost_probe` reads back the durable cursor / seen-counter / searchable-doc / marker state. The `bifrost-consumer-*` scripts (`lag-recovery`, `crash-before-ack`, `search-durability`, `checkpoint-resume`, `completion-cadence`, `hot-path`) under `crates/app/tests/sync-harness/` use this family. The `TestBifrost*` family itself drives no production fetch (it injects synthetic batches), but the consumer it exercises is now a PRODUCTION path for JMAP, Graph, Gmail, and IMAP production sync. The production JMAP path is gated by its own `jmap-*` sync-harness scripts (which drive real provider sync against `saehrimnir`) and `jmap-production-lag-backoff.lua`; the production Graph path by `graph-initial.lua`, the `graph-steady-state-delta.lua` sync `--bench` (the `graph_steady_state_delta` gate), the `graph_consumer_membership_equals_legacy` golden + `hydrate_change_graph_category_and_importance_mapping` / `graph_drive_reconciles_move`-`purge` service tests, and the existing `graph-attachment-*` / `graph-master-category-label-sync` scripts (contacts no longer ride this change-stream consumer - the resident-aux contact pull is gated separately, `crates/app/tests/sync-harness/contacts/`, per the B8 landing commit); the production Gmail path by `gmail-initial.lua`, the `gmail-steady-state-delta.lua` sync `--bench`, `gmail-incremental-steps.lua`, `gmail-production-lag-backoff.lua`, the `gmail_consumer_membership_equals_legacy` golden + the Gmail hydrate-mapping service test, and the existing `gmail-attachment-*` / `gmail-oauth-multi-account` / `gmail-send-as-multi-account-import` scripts. For the consumer's durability contract read the bifrost-migration B3a-infra landing commit, and for the per-provider production wiring read the B3a-cut-jmap, B3a-cut-graph, B3a-cut-gmail, and B3a-cut-imap landing commits.

The bifrost B3b push landing then inverted this lifecycle to keep-attached (the engine stays `attach`ed across kicks with one resident `account_changes_stream` consumer per slot) and lit up push across all four providers, adding new sync-harness gates: the per-transport push scripts `jmap-push-websocket.lua` / `imap-push-idle.lua` (in-process forwarder + reconciler) and `gmail-push-pubsub.lua` / `graph-push-webhook.lua` (the Service-owned out-of-process `push_ingress/` module) each deliver a mock push and assert the resident consumer persists the change at push latency rather than waiting a poll interval, and `bifrost-consumer-sustained-push-bound.lua` pins the Graph move-vs-purge / IMAP threading / deferred-ack accumulator and ack-deferral bound under continuous push with no quiescence window. These required new `saehrimnir` push affordances - JMAP WebSocket `StateChange` push frames, a Gmail Pub/Sub source plus the `users.watch` / `users.stop` endpoints, and Graph `POST /subscriptions` (echo `validationToken`) + a notification POST to the registered loopback `notification_url` - and a harness-mode ingress validation bypass keyed to the mock's signing material, so no real Google/Microsoft endpoint is needed. For the keep-attached lifecycle and push wiring read the B3b landing commit.

The bifrost B3c control/recovery landing then wired the resident slot's pause/recovery surface, adding new sync-harness gates plus a test hook. `jmap-terminated-mid-sync-fails.lua` seeds a JMAP account that is valid at attach, then drives a mid-sync `SyncEvent::Terminated`, asserting the in-flight `start_sync` resolves `result == "failed"` (not a hang) and a follow-up kick fails fast while the slot is parked. `jmap-pause-resume.lua` drives a REAL engine `RetryBudgetExhausted` pause (saehrimnir budget exhaustion via the `jmap-changes-budget-exhaustion.lua` fixture, forcing every account reopen to fail so the three-attempt budget exhausts) so an `AccountControl::Pause` actually transits the engine's `account_control_stream` and the new `resident_control_loop` subscription - it asserts a `sync.account_paused` (`Notification::AccountPaused`) frame is observed and the account is parked, then resumes (re-auth or the new `sync.resume_account` request) and asserts a subsequent kick reaches `completed`. The `TestBifrost*` family gained a `ForceTerminated { recovery }` hook (`TestBifrostHook::ForceTerminated`, mirroring `ForceLag`) that injects a mapped terminal failure on the next event without provider/mock timing; it may SUPPLEMENT but never solely drive a pause gate, because a consumer hook bypasses the real `account_control_tx` broadcast and the subscription. `bifrost_probe` gained `resident_redrive_total` / `resident_redrive_attempt` fields read off the live `ResidentEngine` slot, and `bifrost-consumer-lag-recovery.lua` + `jmap-production-lag-backoff.lua` are extended to assert the bounded exponential backoff re-drives without hot-looping and that a clean caught-up edge resets the attempt counter. The new `sync.resume_account` request (`SyncResumeAccount`) clears a paused-account latch and resumes the attached boundary. For the control / pause / recovery wiring read the B3c landing commit.

The B4a action-pipeline landing then rewired the email-action mutation dispatch off the per-provider `ProviderOps` surface and onto the resident `SyncEngine`, so the action-write gates now exercise the engine path rather than a per-batch provider client. Three new per-provider round-trip gates - `jmap-action-writeback.lua`, `graph-action-writeback.lua`, and `gmail-action-writeback.lua` - drive the real action pipeline (`ActionExecutePlan` -> resident-engine mutation passthrough) against `saehrimnir` and verify each action by SERVER ROUND-TRIP, not by matching the provider's internal wire-op string: each asserts the `action.completed` summary shows the op dispatched REMOTELY (`remote_succeeded >= 1`, `remote_failed == 0`, `local_only == 0` - so a silent local-only degrade that never reached the provider is caught), then resyncs the account and asserts the server-side state reflects the mutation. The existing IMAP write-back scripts are held green across the cut: `imap-writeback-flags.lua` still pins the flag write-back (now via the engine), and `imap-writeback-move-delete.lua` was rewired to verify move/delete by the same server round-trip - dropping its old `UID COPY` / `UID STORE` / `EXPUNGE` request-count needles, because bifrost performs moves via the atomic RFC 6851 UID MOVE and a wire-op needle would be both brittle and wrong. The IMAP write-back path depends on a schema prerequisite this cut also landed: an `imap_uidvalidity` column on the `messages` table, populated at consumer hydrate time (the consumer now keeps the `uidvalidity` it previously dropped out of the decoded IMAP object id), so the action service can reconstruct a valid IMAP `ObjectId` (`imap1:<len>:<folder>:<uidvalidity>:<uid>`) for write-back; Gmail/JMAP/Graph object ids round-trip from the stored provider message id and need no schema change. For the action-dispatch rewire read the B4a landing commit.

The bifrost B12 shared-mailbox / public-folder landing added the namespace scripts under `crates/app/tests/sync-harness/`: `imap-shared-folder-sync.lua`, `imap-shared-folder-revoked.lua`, and `imap-shared-folder-added-after-attach.lua` drive an ACL-shared IMAP folder (`shared-imap-small.toml` / `imap-acl-lifecycle.toml`) through discovery, revocation, and a late-appearing grant; `graph-shared-mailbox-sync.lua`, `graph-delegate-discovery.lua`, `graph-shared-mailbox-action-writeback.lua`, `graph-public-folder-sync.lua`, `graph-public-folder-unpinned-zero-fetch.lua`, and `graph-public-folder-read-only.lua` drive the Graph delegate-mailbox and public-folder surfaces (`shared-graph-small.toml`, `public-folder-small.toml`) through the co-mounted Autodiscover/EWS routes described above; `jmap-shared-account-sync.lua` drives a non-personal JMAP session account (`shared-jmap-small.toml`) through hydration and a rejected foreign mutation; and `push-namespaces.toml` extends `graph-push-webhook.lua` / `imap-push-idle.lua` to prove personal push survives a shared mailbox and a public folder on the same account. All of them route through the service's `ContainerIndex` (`crates/service/src/bifrost/containers.rs`), which attributes every consumer batch to a `NamespaceAttribution` from the container's scope rather than from engine membership tags. For the namespace projection, the container index, and the action-layer preflight, read the B12 landing commit. The namespaced COST contract rides two sync `--bench` gates added post-B12: `graph_shared_mailbox_steady_state` (`graph-shared-mailbox-steady-state.lua`, one mail delta per folder - personal and foreign - per kick, no per-kick delegate rediscovery) and `graph_public_folder_steady_state` (`graph-public-folder-steady-state.lua`, one EWS `FindItem` watermark poll per PINNED public folder, none for unpinned ones - the request count scales with the pin count, never the hierarchy size). The personal-account budgets are protected the other way around: the IMAP per-kick slot rebuild (the only channel a post-attach ACL grant surfaces through) is gated on bifrost's `AccountCapabilities::foreign_namespaces_advertised`, so a personal-only server never pays it, and the steady-state scripts wait out the resident aux pass (5s after attach) before clearing the mock log so the measured window is the delta kick alone.

The B8-groups landing added the directory-group scripts under `crates/app/tests/sync-harness/contacts/`, all three on the Lua fixture `graph-groups.lua`: `graph_groups_pull.lua` (the `graph_groups_pull` sync `--bench` gate - one explicit `test.group_pull` after the resident aux window is fenced out and cleared, asserting the three imported groups' type mapping, id shape, lowercased `member_emails`, and an exact provider-request budget), `graph_groups_reconcile.lua` (four pulls across two change-script steps: prune-stale plus member replace, then a scripted TRANSIENT expansion failure that must keep existing member rows, then a scripted enumeration permission failure that must error with zero writes, then a JMAP account proving `supported == false` is distinguishable from a clean delete-all), and `graph_groups_cadence.lua` (the only gate on the production wiring - it never issues `test.group_pull` and instead waits for `run_aux_pass`'s cycle-zero pull, then asserts the `directory_groups` cadence counter advanced independently of the contact-pull counters). The two failure windows are armed from the fixture's `on("graph", ...)` callbacks keyed on `req.call_index`; the fixture header documents the call-index arithmetic, including that saehrimnir aliases `/members`, `/transitiveMembers` and the `microsoft.graph.user` cast to ONE `list_group_members` counter, and that the cycle-zero aux pull is numbered first. `test.group_pull` / `TestGroupPull` and the `member_emails` field on `TestQueryDbState`'s contact-group rows were added for these gates; the `settings` rows on the same ack back the cadence-counter assertion.

## Deterministic app-data fixtures

Neither the tool nor the bench creates app-data directories - Lua scripts do. `harness.data_dir(suffix, with_key)` creates a per-run app-data directory and, by default, a deterministic non-zero `ratatoskr.key`. The missing-key wedge passes `false`.

`TestSeedAccount` (and friends) creates accounts, labels, and FK-constrained adjacent rows. This must not rely on the dev app's "wipe and seed on every launch" behavior - some tests need to shut down and respawn against the same data directory.

## Trace schema

Trace files are JSONL with versioned records. Each top-level record carries `schema = 1`.

`frames.jsonl`:

```
{ "schema": 1, "ts_ms": 123, "direction": "in" | "out",
  "raw_redacted": "...", "raw_len": 456, "raw_sha256": "...",
  "parsed": { ... } | null }
```

The writer emits `raw_redacted`, never `raw`. Structural redaction is the default posture for strings above a chosen threshold (`<redacted len=N>`). `parsed` is currently always `null`; structural parsed redaction (per-`RequestParams` field allowlist) is future hardening before any credentialed script lands.

`events.jsonl`:

```
{ "schema": 1, "ts_ms": 123, "event": { ... } }
```

`event` is the typed `SpawnEvent` serialization.

`steps.jsonl`:

```
{ "schema": 1, "ts_ms": 123, "step": "...",
  "kind": "spawn" | "request" | "expect_quiet" | "...",
  "transition": "started" | "ok" | "error" | "quiet" | "event" | "..." }
```

When failure-triage tooling starts reading these files, factor the schemas into serde structs and keep readers tolerant of unknown fields for forward compatibility.

## Failure model

When a test fails, the tool preserves a self-contained artefact dir at `target/harness-runs/{service,sync}/<test-name>/run-N/`. The tool writes the run metadata (`run.toml`, copied script, `binary-stdout.log`, `binary-stderr.log`, `spawn-error.txt`); the runtime writes Service diagnostics:

- `frames.jsonl` - every JSON-RPC frame, both directions, timestamped from spawn. Single most useful artefact for drain-ordering / framing bugs.
- `events.jsonl` - every spawn/runtime event observed (`ChildSpawned`, `BootReady`, `Terminal`).
- `steps.jsonl` - the test's step trace.
- `service.stderr` - Service stderr verbatim, per-run, not race-mingled with test stdout.
- `proc-{status,wchan,syscall,stack}.txt` - Linux best-effort `/proc` snapshot at failure-declaration time. Distinguishes "blocked on futex" from "blocked on closed pipe" without re-running.
- `data-dir/` - copy of the test's app-data dir at failure time (SQLite WAL state, lockfile, key file, `clean_shutdown` sentinel).
- `runtime-outcome.json` - runtime-side exit reason (clean, harness-killed-on-backstop, child-exited, signal, etc.).

On success, the artefact directory is deleted unless `--keep-artefacts` is passed or the frontmatter sets `preserve_data_dir: on_success_too`. Only the success path ever deletes: an interrupt, a panic or an early return keeps the directory. Delete `target/harness-runs/` to sweep what accumulates.

The data dir copy, protocol/step trace, and `/proc` snapshot for real subprocesses are the pieces of state that today's tokio-test pattern destroys or never records (`DataDirGuard::Drop` / `TestDataDir::Drop` unconditional cleanup; no structured frame/step capture). Recovering them is the largest single jump in debug ergonomics: the difference between "the test hung, re-run with verbose logging" and "the writer task exited at frame 47 while the shutdown handler was awaiting an `ack` that the dispatch loop's in-flight counter shows is still parked at 1."

## CLI surface

Each command is a `[program.*]` entry in `brokkr.toml` that owns the
`harness` profile and, for `service` and `sync`, the `ratatoskr` peer.
Arguments after the program name go to the tool verbatim.

```
brokkr run service                                      # list discovered scripts + frontmatter
brokkr run service <SCRIPT>                             # run one, PASS/FAIL
brokkr run service <SCRIPT> -N 200                      # single-script soak
brokkr run service <DIR> -N 50                          # cohort cycles
brokkr run service --all [--filter X] [-N 50]           # run everything
brokkr run sync                                         # list discovered sync-harness scripts
brokkr run sync <SCRIPT>                                # run one, PASS/FAIL
brokkr run sync --all [--filter X] [--include-ignored]  # run every discovered script
brokkr run mock-serve --fixture NAME                    # saehrimnir in the foreground
brokkr bench sync --script <SCRIPT> [--iterations N]    # measure one (3 iterations by default)
brokkr run gate check <NAME> <UUID>                     # judge a stored run against its gate
brokkr run gate baseline <NAME> <UUID>                  # snapshot a run as this host's baseline
brokkr run gate list                                    # gates and their baseline state
```

The tool does not embed the Lua VM or `ServiceClient`; it never speaks JSON-RPC.

- Run-shape flags (`-N`, `--keep-going`, `--keep-artefacts`) need a `SCRIPT` or `--all`;
  `--filter` and `--include-ignored` need `--all`. The profile is chosen on `brokkr run`,
  not by the tool.
- `service` cohorts stop at the first failure unless `--keep-going`. `sync --all` always
  keeps going: each script gets its own run dir, so a later failure cannot clobber an
  earlier one's triage artefacts.
- `--filter` substring-matches the discovered script name, not its path. Scripts carrying
  `expected: ignored` are skipped unless `--include-ignored`. An empty discovery directory, or
  a filter that matches nothing, is a hard error.
- Every fixture-backed run starts its own saehrimnir, including a service cohort's scripts:
  there is no mock shared across scripts or bench iterations, so every run sees the fixture
  fresh, at the price of the mock's startup each time.
- On SIGINT or SIGTERM (which `brokkr run` forwards) the running harness child's process
  group gets SIGTERM, then SIGKILL after one second, and the tool exits 130 with the artefact
  dir kept.

### Benches and gates

`brokkr bench sync --script X` builds `ratatoskr` under the `harness` profile and runs it once
per iteration, a fresh mock each time. The bench stores, per iteration, in `record`:
`exit_code`, `success`, `elapsed_ms` (the marker span when the script emitted one, else the
harness wall), `marker_span`, `wall_ms`, and `meta` - the script's `write_summary()` object.
A failed harness run still completes the iteration with `success = 0`; only a harness that
wrote no result file fails it. `--commit REF` and `--rounds` are brokkr's own and work as for
any bench.

`harness gate check NAME UUID` reads the run through `brokkr results UUID --json`, picks the
best iteration itself (lowest `record.elapsed_ms` among successful iterations - not brokkr's
fastest-wall pick), and applies the rules in `tools/gates.toml` against this host's baseline.
Metrics are `elapsed_ms`, `success`, `exit_code`, `sidecar.*` (from the best iteration's
`ratatoskr` child; `sidecar.rss_peak_kb`, the one every gate uses, is the larger of brokkr's
`peak_rss_kb` and `peak_vm_hwm_kb`, the meaning brokkr's retired gate gave it) and `meta.KEY`. It refuses
(exit 2) when the run and the baseline measured different things: another bench, script, host,
target, profile or feature set.

Baselines are committed snapshots, `tools/gate-baselines/NAME/HOST.json`, holding the baseline
run's full `results --json` document, with a UUID pin in `tools/gates.toml` as provenance.
`gate check` reads the baseline from the snapshot, never from brokkr. The reason is the
incident the old `gate.db` was committed for: a baseline's numbers lived in exactly one place,
something deleted it, and every baseline on the host was orphaned at once. brokkr stores bench
runs on its results server, outside the repo, so a bare UUID pin would bring that back. Re-recording a lost
baseline is not a recovery either - with `max_delta = 0` and `equal_to_baseline` rules it
silently rebases the gate onto current numbers, blessing whatever regression is present.

`gate baseline` refuses a run that did not complete, ran another script or host, has a failed
iteration, or lacks a metric the gate names; a dirty tree gets a loud warning. Replacing an
existing snapshot says that it re-anchors every baseline-relative rule. There is no cohort form
of either command: repinning is a per-gate decision, made with a reason.

The baselines brokkr recorded into `gate.db` are not readable on this path, so every gate in
`tools/gates.toml` starts without one and awaits re-recording per host.

## Reading a moved number

Two rules for interpreting a gate whose measurement has shifted. Both are about
measurement rather than code, and both were learned by getting them wrong first.

**A request-count regression is not proof of a code regression.** Attribute only
after running the comparison at the parent commit. A Graph gate once read 4
against a documented 2 and looked like the same defect as a genuine IMAP
regression measured the same afternoon; a run at the parent commit measured 4
there too. The extra pair was the resident auxiliary pass firing five seconds
after attach, inside the measured window - a script that fenced its window too
loosely, not a code change. The fix belonged in the script.

**When a gate's `baseline_label` and its measurement disagree, the label is the
evidence and the measurement is the claim.** The baseline snapshot holds the
numbers, but the label is the only record of what a metric SHOULD read and why. Write labels that say what the number is made of (which
requests, which window, what is amortized), because that sentence is what a
future reader has to reason against. Repin a baseline only when you can state
why the new number is correct - never to make a red gate green.

## Out of scope

- **Replacing ratatoskr's correctness assertions.** The Lua scripts drive `ServiceClient` methods and assert on returned values; they don't bypass ratatoskr's invariants.
- **Speaking JSON-RPC from the tool.** `ServiceClient` lives in `app`; the tool spawns the binary that embeds it and never parses the wire.
- **Replacing `brokkr test`.** The cargo single-test runner stays. Service IO-boundary tests use the new harness; everything else uses `brokkr test`.
- **Fixing the underlying Service bugs.** The harness exists to make bugs deterministic and diagnosable, not to hide them. The Service side owns the drain-ordering / class-aware emit / crashloop fixes.
- **Migrating every existing tokio test.** The new harness coexists with libtest. Unit-style `#[tokio::test]` functions stay there. The migration target is the Service IO-boundary cohort.
- **Owning the mock servers.** Ratatoskr owns the mock's lifecycle (start, readiness, endpoints, teardown) but not the mock: protocol mocks live in `../sæhrimnir`.
- **CI-only features.** First user is a local developer root-causing a flake. CI integration follows once the local story works.
