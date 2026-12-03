## MODIFIED Requirements

### Requirement: Identical requests share one run

`SingleFlight` SHALL deduplicate concurrent synchronous calls with the same key using `Mutex` and `Condvar` without requiring Tokio, returning the same cloned value or shared error to every waiting caller.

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
