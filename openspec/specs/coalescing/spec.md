# coalescing Specification

## Purpose

How a unixd daemon runs one upstream call for concurrent identical requests, and why the daemon and the direct path produce identical results.

## Requirements

### Requirement: Identical requests share one run

`SingleFlight` SHALL deduplicate concurrent synchronous calls with the same key using `Mutex`, `Condvar`, and `DropGuard` cleanup without `catch_unwind` control flow, and `unixd-tokio::AsyncSingleFlight` SHALL evaluate caller work outside its map mutex so re-entrant work cannot deadlock.

#### Scenario: Ten identical calls

- **WHEN** ten threads call `SingleFlight::run` with the same key while the work takes 100 ms
- **THEN** the work runs once and all ten receive its value

#### Scenario: Distinct keys

- **WHEN** two threads call with different keys
- **THEN** both works run concurrently

#### Scenario: Shared failure

- **WHEN** the work fails with a timeout while three callers wait
- **THEN** all three receive the timeout error and nothing is cached

#### Scenario: Optional async single-flight

- **WHEN** the `tokio` feature is enabled and ten tasks call `AsyncSingleFlight::run` with the same key
- **THEN** the work runs once and all ten tasks receive the same value

#### Scenario: Async work runs outside the map mutex

- **WHEN** an `AsyncSingleFlight::run` closure inspects or calls into the same `AsyncSingleFlight` under a different key before returning its future
- **THEN** the call completes without deadlocking

### Requirement: A disconnecting caller does not cancel the work

The work SHALL continue when the caller that started it is dropped, as long as
another caller waits or drain has not ended.

#### Scenario: Leader dropped

- **WHEN** the first caller is dropped after the work starts and a second caller waits
- **THEN** the second caller receives the value

### Requirement: Both paths give the same result

A request served by the daemon and the same request served by the direct path
SHALL give identical normalized output and identical cache entries.

#### Scenario: Cross-mode equivalence

- **WHEN** one fixture request runs through the daemon client with cache root A and through the direct path with cache root B
- **THEN** the outputs are equal and the entry files in A and B have equal values and horizons
