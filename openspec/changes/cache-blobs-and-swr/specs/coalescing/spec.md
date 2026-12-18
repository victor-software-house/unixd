# coalescing Delta Specification

## ADDED Requirements

### Requirement: Deduplicated background trigger on AsyncSingleFlight

`unixd-tokio::AsyncSingleFlight` SHALL provide `trigger(key, work) -> bool` that shares the same active-flight table as `run`, spawns `work` once when no flight is active for `key`, and returns `false` without spawning when either a foreground `run` or background `trigger` is already active.

#### Scenario: Background trigger coalesces with concurrent foreground run

- **WHEN** `AsyncSingleFlight::trigger` starts a refresh for key `"k"` and a concurrent caller invokes `AsyncSingleFlight::run` for `"k"` before completion
- **THEN** `work` executes exactly once and the foreground caller receives the background flight's result

#### Scenario: Duplicate background trigger is a no-op

- **WHEN** `AsyncSingleFlight::trigger` is called twice concurrently for key `"k"`
- **THEN** the first call returns `true`, the second returns `false`, and `work` executes once
