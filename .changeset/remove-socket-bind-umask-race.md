---
"unixd": patch
---

Stop mutating process-wide `umask` inside `unixd_os::socket::bind_private_socket` so concurrent threads creating directories or temporary files keep their execute bits.
Validate the parent directory via `open(..., O_DIRECTORY | O_NOFOLLOW)` and `fstat` (`0700` user-owned).
Use `fchmod(fd, 0600)` before `bind` on Linux and `fchmodat(dir_fd, name, 0600, AT_SYMLINK_NOFOLLOW)` before `listen` on macOS.
