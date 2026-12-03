## MODIFIED Requirements

### Requirement: No async runtime

Default `unixd` and `unixd-cache` SHALL depend on no async runtime.

#### Scenario: Dependency tree

- **WHEN** `mise run check:runtime-free` runs
- **THEN** neither `cargo tree -p unixd-cache --edges normal` nor `cargo tree -p unixd --edges normal` contains `tokio`

## ADDED Requirements

### Requirement: Friendly duration configuration without humantime-serde

`unixd-cache::Limits` SHALL deserialize duration fields from human-friendly duration strings (such as `30d`, `24h`, `1h`, `0s`) without `humantime-serde`.

#### Scenario: Config durations parse without humantime-serde

- **WHEN** a consumer deserializes `unixd_cache::Limits` with `unused_after = "14d"` and `touch_after = "30m"`
- **THEN** the parsed durations equal 14 days and 30 minutes
