# AGENTS — `podmesh-windows-mount` (v2.5.3)

## Instructions for Autonomous AI Agents & Human Operators

1. **Understand the Two Mount Modes & DPAPI Scopes Before Diagnosing `Z:\` over SSH**:
   - **Pure Userland Mode (Default & Encouraged)**: Configured via `install-userland` (`Session 1`, `/RL LIMITED`, `DataProtectionScope::CurrentUser`). `Z:\` is visible to the interactive user in `Session 1`, **NOT** to `sshd` (`Session 0`). Verify via `podmesh-windows-mount.exe status Z: <ENDPOINT>`.
   - **Global Mode (Under the Hood)**: Configured via `install-global` (`SYSTEM` + `-o FileSecurity=D:P(A;;FA;;;WD)` + `DataProtectionScope::LocalMachine`). Exposes `\GLOBAL??\Z:` across both `Session 0` and `Session 1`.
2. **Fail-Closed Credentials, Strict SID Allowlist & Zero `CommandLine` Secrets**:
   - Provision secrets via `provision-dpapi [--global]` (reading `MESHFS_SECRET_KEY` from environment, never CLI arguments). Secret files, DPAPI blobs, and RC tokens enforce strict `Owner` + `Allow` ACE SID allowlists (`{S-1-5-18, S-1-5-32-544}` in Global mode; `{S-1-5-18, S-1-5-32-544, CurrentUser}` in Userland mode), and `status` is strictly read-only.
3. **Never Kill `rclone.exe` Indiscriminately**:
   - Always use `podmesh-windows-mount.exe unmount <DRIVE> [--global]` so the authenticated per-drive VFS writeback cache drains (`uploadsInProgress == 0`) before unmounting.
