## MODIFIED Requirements

### Requirement: Secrets stay in memory

Under the optional `secrets` feature, `SecretStore` SHALL keep secrets in memory only in `secrecy::SecretBox`, harden the process (`RLIMIT_CORE = 0`, Linux `PR_SET_DUMPABLE = 0`), and sweep expired entries lazily and via a condition-variable thread without Tokio.

#### Scenario: No core dump

- **WHEN** a process creates a store with no Tokio runtime
- **THEN** `getrlimit(RLIMIT_CORE)` reads 0 for both limits, on Linux the process is not dumpable, and the store parks with zero wakeups while empty
