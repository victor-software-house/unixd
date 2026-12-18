---
"unixd": minor
---

Add barrier synchronization (`unixd_os::private::sync_file_barrier`), content-addressed binary blobs with optional adaptive `lz4` compression (`lz4_flex`), HTTP `Validator` metadata with zero-rewrite `KeyLock::revalidate`, unified blob garbage collection in `unixd-cache`, and `AsyncSingleFlight::trigger` for deduplicated background refreshes in `unixd-tokio`.
