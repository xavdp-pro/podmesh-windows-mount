# LAW — `podmesh-windows-mount` (v2.5.3)

## Non-Negotiable Invariants

1. **Userland-First Default (`install-userland` / `daemon`)**:
   - By default, the FUSE drive (`Z:\`) MUST be mounted in **Pure Userland** inside the user's interactive session (`Session 1`, `/RL LIMITED`, `DataProtectionScope::CurrentUser`) without requiring `SYSTEM` or Administrator privilege escalation at runtime.
2. **Explicit Under-the-Hood Global Mode (`install-global` / `--global`)**:
   - Because Windows NT isolates userland DOS devices (`\Sessions\0\DosDevices\<LUID>\Z:`) from `Session 0` (`sshd` / services), `podmesh-windows-mount` keeps an explicit **Global Mode (`install-global`)** (`SYSTEM` + `-o FileSecurity=D:P(A;;FA;;;WD)` + `DataProtectionScope::LocalMachine` -> `\GLOBAL??\Z:`) for cross-session service/SSH visibility.
3. **Fail-Closed Secrets, Strict SID Allowlist + Owner Validation & Zero `CommandLine` Exposure**:
   - Zero hardcoded fallback keys are permitted. Secrets, DPAPI blobs, and RC tokens MUST be staged atomically with pre-locked `.NET` `FileSecurity`/`DirectorySecurity` DACLs (`SetAccessRuleProtection($true, $false)` + explicit ACE wipe), verified against strict SID allowlists (`{S-1-5-18, S-1-5-32-544}` in Global mode; `{S-1-5-18, S-1-5-32-544, CurrentUser}` in Userland mode) for both `Owner` and every `Allow` ACE, and MUST NEVER appear in `Win32_Process.CommandLine`.
4. **Native Windowless Supervision (`CREATE_NO_WINDOW`) & Authenticated Per-Drive RC**:
   - Background execution MUST use native Win32 `CREATE_NO_WINDOW` (`0x08000000`) supervision (`supervise`) and protect each drive's loopback RC port (`5572 + ('Z' - drive)`) with an independent 128-bit CSPRNG token (`--rc-user=podmesh`).
5. **Graceful Cache Drain & Non-Destructive Stranded Cache Receipt**:
   - Unmounting (`unmount`) MUST verify via authenticated RC (`/vfs/stats`) that `uploadsInProgress == 0` and `uploadsQueued == 0` before calling `/core/quit`, and preserve dirty cache extents with `podmesh-windows-stranded-cache.json` if drain times out.
