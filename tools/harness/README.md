# harness

Ratatoskr's service and sync harness orchestrator (package
`ratatoskr-harness`, bin `harness`). It replaces brokkr's former
`service`, `sync` and `mock-serve` commands and is run through
`brokkr run`. It never builds anything: commands that run scripts need the
`ratatoskr` binary, which `brokkr run --with ratatoskr` builds and hands over
in `BROKKR_WITH_EXE`. Without it they refuse and print the invocation to use.

## Invocations

```sh
# service-harness scripts (crates/app/tests/service-harness/)
brokkr run harness -- service                          # list
brokkr run --profile harness --with ratatoskr harness -- service SCRIPT
brokkr run --profile harness --with ratatoskr harness -- service SCRIPT -N 50 --keep-going
brokkr run --profile harness --with ratatoskr harness -- service crates/app/tests/service-harness/t1
brokkr run --profile harness --with ratatoskr harness -- service --all [--filter t1/] [--include-ignored]

# sync-harness scripts (crates/app/tests/sync-harness/)
brokkr run harness -- sync                             # list
brokkr run --profile harness --with ratatoskr harness -- sync SCRIPT
brokkr run --profile harness --with ratatoskr harness -- sync --all [--filter jmap] [--include-ignored]

# saehrimnir in the foreground for manual sessions
brokkr run harness -- mock-serve --fixture NAME

# gates
brokkr run harness -- gate --help
```

Flags:

- `--keep-artefacts` keeps a run's artefact dir after a success.
- `-N/--repeat COUNT` (service): iterations of one script, or cycles of a
  cohort.
- `--keep-going` (service): continue past a failure. Service cohorts stop at
  the first failure by default; `sync --all` always keeps going.
- `--filter SUBSTRING` and `--include-ignored` (with `--all`): narrow the
  cohort by script name; include `expected: ignored` scripts.

Script paths are resolved from the directory `brokkr run` was invoked in.
The project root is the nearest directory above it holding both
`brokkr.toml` and `Cargo.toml`.

Benching a sync script is `brokkr bench sync --script X`, not this tool.

## Frontmatter

A leading block of `--` comments, ended by a blank line or a bare `--`:

```lua
-- description: Verify the Service exits with code 73 when the keyfile is missing
-- expected: ignored
-- ceiling: 30s
-- preserve_data_dir: on_success_too
-- fixture: jmap-small
-- protocol: jmap
```

`fixture` is required for sync scripts and optional for service scripts.
`ceiling` (default 60s; bare numbers are seconds; `ms`, `s`, `m`, `h`) is a
wall-clock backstop: the run's process group is SIGKILLed when it expires.
Unknown lowercase keys, duplicates and malformed values are refused.

## What a run gets

The tool spawns `<BROKKR_WITH_EXE> --test-harness SCRIPT` in its own
process group, from the project root, with:

- `RATATOSKR_HARNESS_ARTEFACT_DIR` - the run's artefact dir
- `RATATOSKR_HARNESS_BIN_DIR` - the directory holding the binary
- `RATATOSKR_HARNESS_MOCK_BINARY`, `RATATOSKR_HARNESS_FIXTURES_DIR` - only
  when the script declares a fixture; the app's runtime starts saehrimnir
  itself

The mock settings come from `[data.harness]` in `brokkr.toml`
(`mock_server_binary`, `fixtures_dir`; relative paths from the project
root). A fixture-declaring script is refused before anything runs when that
table is missing, the binary does not exist, or the fixture does not
resolve.

## Artefacts

```text
target/harness-runs/service/<test>/run-N/
target/harness-runs/sync/<test>/run-N/
target/harness-runs/mock/               mock-serve's readiness sentinel
```

Not `target/harness/`, which is cargo's output dir for the `harness` profile.

`<test>` is the script's file stem; N is one past the highest existing
`run-N`. Each run dir holds `run.toml`, a copy of the script,
`binary-stdout.log`, `binary-stderr.log` (`spawn-error.txt` if the spawn
failed), plus whatever the runtime writes (sync and fixture-backed service
runs put the mock's output in `mock/`).

A dir is deleted after a success unless `--keep-artefacts` or
`preserve_data_dir: on_success_too` applies. It is kept after a failure, an
interrupt, or any error part-way through.

## Exit codes and signals

0 pass, 1 a script failed, 2 a usage or config error, 130 interrupted.
On SIGINT or SIGTERM (which `brokkr run` forwards) the running harness
child's process group gets SIGTERM, then SIGKILL after one second, and the
tool exits 130 with the artefact dir kept. `mock-serve` gives saehrimnir
1.5 s before SIGKILL and exits 0.
