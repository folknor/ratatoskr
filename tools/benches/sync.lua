-- Sync-harness bench: one iteration runs one sync-harness script against a
-- fresh saehrimnir mock and records what the gate verdict tool
-- (`harness gate check`) judges.
--
-- The built target is the `ratatoskr` binary under the `harness` profile. Its
-- `--test-harness SCRIPT` mode owns the whole run, mock lifecycle included:
-- given RATATOSKR_HARNESS_MOCK_BINARY and RATATOSKR_HARNESS_FIXTURES_DIR it
-- spawns saehrimnir for the script's `-- fixture:` frontmatter, exports the
-- RATATOSKR_TEST_*_ENDPOINT variables and tears the mock down on exit. A
-- script bench runs one child at a time, so nothing here could keep the mock
-- alive beside the harness.
--
-- The harness reports through two files the bench pre-creates as outputs,
-- since a bench reads only through its own handles:
--   RATATOSKR_HARNESS_RESULT_FILE  - success, error, marker_span_ms, wall_ms
--   RATATOSKR_HARNESS_SUMMARY_FILE - the script's own write_summary() object
--
-- A failed harness run still completes the iteration; it records
-- success = 0 and the verdict tool fails the gate on it. Only a harness that
-- produced no result file at all (it never started, or was killed) fails the
-- iteration.

local function harness_config()
    local data = config().data
    local harness = data and data.harness
    if harness == nil then
        fail("brokkr.toml has no [data.harness] table (mock_server_binary, fixtures_dir)")
    end
    return harness
end

function bench(params)
    local harness = harness_config()
    local artefacts = scratch("harness")
    local result_file = output("result.json")
    local summary_file = output("summary.json")

    local r = binary_with({
        env = {
            RATATOSKR_HARNESS_ARTEFACT_DIR = artefacts.path,
            RATATOSKR_HARNESS_MOCK_BINARY = harness.mock_server_binary,
            RATATOSKR_HARNESS_FIXTURES_DIR = harness.fixtures_dir,
            RATATOSKR_HARNESS_RESULT_FILE = result_file.path,
            RATATOSKR_HARNESS_SUMMARY_FILE = summary_file.path,
        },
        writes = { artefacts, result_file, summary_file },
        measured = true,
    }, "--test-harness", params.script)

    -- The runtime writes both files on every exit path that got as far as
    -- starting, so a missing one means the harness never ran; read() then
    -- fails the iteration with brokkr's own reason.
    local result = json.decode(read(result_file))
    local meta = json.decode(read(summary_file))

    local span = result.marker_span_ms
    local has_span = span ~= nil and span ~= json.null
    record.exit_code = r.exit or -1
    record.signal = r.signal or json.null
    record.success = (result.success and r.exit == 0) and 1 or 0
    record.error = result.error or json.null
    record.elapsed_ms = has_span and span or result.wall_ms
    record.marker_span = has_span
    record.wall_ms = result.wall_ms
    record.meta = meta
end
