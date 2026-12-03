---
"unixd-cache": patch!
---

Migrate `unixd-cache` onto shared `unixd-os` primitives, single-pass `RawValue` decoding, and generic `Clock` injection without `Arc<dyn Clock>`.
