# PodMesh Windows Mount (`podmesh-windows-mount` v2.5.6)

Native Windows 11 / Windows Server FUSE Drive Mount Utility (`Z:\`) for the **PodMesh MeshFS 4 MiB BLAKE3 Content-Addressable Storage (CAS)** engine, powered by **WinFsp 2.0** (`#![forbid(unsafe_code)]`, pure Rust `std`).

---

## Architectural Philosophy: Pure Userland by Default, Global Mode Under the Hood

In accordance with **Shaper OS / PodMesh Sovereignty Laws**, `podmesh-windows-mount` enforces a **Userland-First** security posture while providing an explicit, documented **Global Mode (`--global` / `install-global`)** when cross-session visibility (`sshd` Session 0 + `explorer.exe` Session 1) is required.

| Mode | Command | Windows NT Namespace & DPAPI Scope | Privileges Required | Visible in `explorer.exe` (Session 1 GUI) | Visible in `sshd` (Session 0 SSH) & Services | Recommended Use Case |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **1. Pure Userland (DEFAULT & ENCOURAGED)** | `daemon` / `install-userland` | `\Sessions\0\DosDevices\<User-LUID>\Z:` + `DataProtectionScope::CurrentUser` | **None** (`/RL LIMITED`, standard user token) | Yes (Native Drive `Z:`) | No (Isolated from Session 0 by Windows NT) | **Default desktop & workstation usage.** Zero privilege escalation; drive only exists inside the user's interactive session. |
| **2. Global System Mode (Under the Hood)** | `daemon --global` / `install-global` | `\GLOBAL??\Z:` (`FileSecurity=D:P(A;;FA;;;WD)`) + `DataProtectionScope::LocalMachine` | **Administrator / `SYSTEM`** (`/RL HIGHEST`) | Yes (Full Read/Write) | Yes (`Test-Path Z:\ == True` in SSH) | **AI-Agent SSH automation & CI/CD** where `sshd` (Session 0) and the GUI user (Session 1) must inspect and mutate `Z:\` simultaneously. |

> [!IMPORTANT]
> **Critical Note for Humans and AI Agents (`Session 0` vs `Session 1` Isolation):**
> When `Z:` is mounted in the default **Pure Userland** mode (`install-userland`), Windows NT intentionally isolates the DOS device letter `Z:` to the interactive user's Logon Session (`Session 1`). Therefore, running `dir Z:\` or `Test-Path Z:\` from an **OpenSSH (`sshd`) session (`Session 0`)** will return `Drive not found` even though `Z:\` is healthy and mounted in `explorer.exe`.
> - To verify a Pure Userland mount, run `podmesh-windows-mount.exe status [DRIVE] [ENDPOINT]`, which authenticates against the per-drive loopback RC API (`127.0.0.1:5572` for `Z:`, `127.0.0.1:5573` for `Y:`, etc.) using the restricted 128-bit CSPRNG token file.
> - If an AI Agent or service connecting via `sshd` (`Session 0`) needs direct filesystem access to `Z:\`, explicitly activate **Global Mode**:
>   `podmesh-windows-mount.exe install-global Z: http://<MESHFS_S3_HOST>:9000 <BUCKET>`

---

## Key Security & Reliability Features in v2.5.6

1. **Fail-Closed Credential Resolution & Windows DPAPI Secret Store**:
   - Zero hardcoded fallback keys: refuses to start (`FAIL-CLOSED`) if no valid credentials are provisioned.
   - Native Windows DPAPI provisioning (`provision-dpapi` / `verify-dpapi`): encrypts the S3 secret key with `DataProtectionScope::LocalMachine` for Global `SYSTEM` mounts (`secret-machine.dpapi`) or `DataProtectionScope::CurrentUser` for Userland mounts (`secret-user.dpapi`), keeping zero plaintext secrets on disk.
2. **Strict Locale-Independent Windows SID Allowlist & Owner Enforcement**:
   - Credential files (`windows-mount.env`), DPAPI blobs (`*.dpapi`), and RC loopback tokens (`rc-*.token`) are verified against a strict SID allowlist (`{S-1-5-18, S-1-5-32-544}` for both `Owner` and every `Allow` ACE in Global mode; `{S-1-5-18, S-1-5-32-544, CurrentUser}` in Userland mode), rejecting unauthorized explicit ACEs and token-squat files (`SECURITY VIOLATION`).
   - Provisioned directories and secret files are atomically staged and locked before writing via `.NET` `DirectorySecurity` / `FileSecurity` (`SetAccessRuleProtection($true, $false)` + full explicit ACE replacement).
3. **Zero Command-Line Secret Exposure & Authenticated Per-Drive RC Loopback**:
   - S3 keys and `RCLONE_RC_PASS` are passed exclusively through process environment blocks — never on `rclone.exe` command-line arguments (`Win32_Process.CommandLine`).
   - Each drive uses an independent 128-bit CSPRNG RC token (`--rc-user=podmesh`) and deterministic loopback port (`5572` for `Z:`, `5573` for `Y:`, etc.), probed directly over `std::net::TcpStream` without exposing credentials in helper subprocesses.
4. **Bounded VFS Cache & Non-Destructive Stranded Cache Receipt**:
   - Caps local VFS writeback cache (`--vfs-cache-max-size=10G` by default) and preserves dirty extents with an auditable receipt (`podmesh-windows-stranded-cache.json`) if unmount drain times out.

---

## Quick Start (CLI Reference)

```powershell
# 1. Provision DPAPI-encrypted S3 secret (Global Machine Scope for Session 0 SYSTEM)
$env:MESHFS_SECRET_KEY = "<YOUR_S3_SECRET_KEY>"
& "C:\Program Files\PodMesh\podmesh-windows-mount.exe" provision-dpapi --global
Remove-Item Env:\MESHFS_SECRET_KEY

# Store only the public S3 Access Key ID in windows-mount.env and replace its DACL strictly
$envPath = "C:\ProgramData\PodMesh\windows-mount.env"
Set-Content -Path $envPath -Value "MESHFS_ACCESS_KEY=<YOUR_S3_ACCESS_KEY>" -Encoding Ascii
$acl = New-Object System.Security.AccessControl.FileSecurity; $acl.SetAccessRuleProtection($true, $false); $acl.SetOwner([System.Security.Principal.SecurityIdentifier]::new("S-1-5-32-544")); $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule([System.Security.Principal.SecurityIdentifier]::new("S-1-5-18"), "FullControl", "Allow"))); $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule([System.Security.Principal.SecurityIdentifier]::new("S-1-5-32-544"), "FullControl", "Allow"))); Set-Acl -LiteralPath $envPath -AclObject $acl

# 2. Default & Recommended: Configure persistent Pure Userland auto-mount at logon (Session 1)
& "C:\Program Files\PodMesh\podmesh-windows-mount.exe" install-userland Z: http://127.0.0.1:9000 meshfs-default
schtasks /Run /TN "PodMesh-MeshFS-Drive"

# 3. Optional (Under the Hood): Configure Global Mode so sshd (Session 0) + Explorer (Session 1) both see Z:
& "C:\Program Files\PodMesh\podmesh-windows-mount.exe" install-global Z: http://127.0.0.1:9000 meshfs-default
schtasks /Run /TN "PodMesh-MeshFS-Drive"

# 4. Verify MeshFS Gateway Health & Authenticated VFS RC Status
& "C:\Program Files\PodMesh\podmesh-windows-mount.exe" status Z: http://127.0.0.1:9000 --global

# 5. Graceful Unmount (Drains VFS writeback cache before detaching Z:)
& "C:\Program Files\PodMesh\podmesh-windows-mount.exe" unmount Z: --global
```

## Work with Xavier de Poorter

I design and build infrastructure, custom applications and SaaS products. If you’re starting a project or need help with an existing system, email me directly at [xavier@xavdp.pro](mailto:xavier@xavdp.pro). A few lines about what you want to build or improve are enough. [Explore my work](https://xavdp.pro/).

---

## Support

If you find this project useful and would like to support its development, you can buy me a coffee:

[![Buy Me A Coffee](https://img.shields.io/badge/Buy%20Me%20A%20Coffee-support-FFDD00?style=for-the-badge&logo=buy-me-a-coffee&logoColor=black)](https://buymeacoffee.com/xavdp)
