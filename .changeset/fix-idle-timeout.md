---
"unixd": patch
---

Wake `McpUdsServer::serve` and `McpRouter::serve` through a non-blocking drain pipe when the last in-flight request completes so `HttpLimits::idle_timeout` arms promptly instead of blocking indefinitely after serving requests.
