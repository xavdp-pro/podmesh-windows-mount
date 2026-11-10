# AI-First Installation & Configuration Guide (`podmesh-windows-mount` v2.5.3)

This runbook is designed for **autonomous AI Agents** and **Human System Administrators** deploying and operating the native Windows 11 FUSE drive (`Z:\`) backed by **PodMesh MeshFS 4 MiB BLAKE3 CAS**.

---

## 1. Core Doctrine: Pure Userland by Default vs. Global Mode Under the Hood

### Mode A: Pure Userland Mode (DEFAULT & STRONGLY ENCOURAGED)
- **Why we encourage Pure Userland**: Following the Shaper OS userland-first security principle, a filesystem mount should run with the minimum necessary privileges (`Session 1`, `/RL LIMITED`, standard user token) without escalating to `SYSTEM` or Administrator at runtime.
- **How to configure**:
  ```powershell
  $env:MESHFS_SECRET_KEY = "<S3_SECRET_KEY>"
  & "C:\Program Files\PodMesh\podmesh-windows-mount.exe" provision-dpapi
  Remove-Item Env:\MESHFS_SECRET_KEY

  New-Item -ItemType Directory -Force "$env:APPDATA\PodMesh" | Out-Null
  $envPath = "$env:APPDATA\PodMesh\windows-mount.env"
  Set-Content -Path $envPath -Value "MESHFS_ACCESS_KEY=<S3_ACCESS_KEY>" -Encoding Ascii
  $me = [System.Security.Principal.WindowsIdentity]::GetCurrent().User; $acl = New-Object System.Security.AccessControl.FileSecurity; $acl.SetAccessRuleProtection($true, $false); $acl.SetOwner($me); foreach ($s in @("S-1-5-18","S-1-5-32-544",$me.Value)) { $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule([System.Security.Principal.SecurityIdentifier]::new($s), "FullControl", "Allow"))) }; Set-Acl -LiteralPath $envPath -AclObject $acl

  & "C:\Program Files\PodMesh\podmesh-windows-mount.exe" install-userland Z: http://<MESHFS_S3_HOST>:9000 meshfs-default
  schtasks /Run /TN "PodMesh-MeshFS-Drive"
  ```
- **Crucial Behavior for AI Agents over SSH (`Session 0`)**:
  - In Pure Userland mode, Windows NT creates the drive letter inside the interactive user's local Logon Session namespace (`\Sessions\0\DosDevices\<User-LUID>\Z:`).
  - Consequently, `explorer.exe` and all GUI applications in `Session 1` see and use `Z:\` normally, **but an SSH session (`sshd` running in `Session 0`) will see `Test-Path Z:\ == False`**.
  - **How an AI Agent verifies a mount**:
    1. Check that both `podmesh-windows-mount` (supervisor) and `rclone` are running, with zero secrets in `CommandLine`:
       `Get-CimInstance Win32_Process -Filter "Name='rclone.exe'" | Select-Object ProcessId, SessionId, CommandLine`
    2. Run authenticated health status:
       `& "C:\Program Files\PodMesh\podmesh-windows-mount.exe" status Z: http://<MESHFS_S3_HOST>:9000`

---

### Mode B: Global Administrator/SYSTEM Mode (Kept Under the Hood for SSH / Service Access)
- **When to use**: When an AI Agent connected via `sshd` (`Session 0`), a CI/CD runner, or a Windows Service must directly read/write `Z:\` (`dir Z:\`, `Get-ChildItem Z:\`) at the exact same time as the human user in `explorer.exe` (`Session 1`).
- **How it works under the hood**:
  - Encrypts the S3 secret key with `DataProtectionScope::LocalMachine` (`C:\ProgramData\PodMesh\secret-machine.dpapi`) so `NT AUTHORITY\SYSTEM` in `Session 0` can decrypt secrets provisioned by an Administrator without storing plaintext secrets on disk.
  - Runs the `supervise` loop under `NT AUTHORITY\SYSTEM` (`/RU "SYSTEM" /RL HIGHEST /SC ONSTART`) with `-o FileSecurity=D:P(A;;FA;;;WD)` -> `\GLOBAL??\Z:`.
- **How to activate Global Mode**:
  ```powershell
  $env:MESHFS_SECRET_KEY = "<S3_SECRET_KEY>"
  & "C:\Program Files\PodMesh\podmesh-windows-mount.exe" provision-dpapi --global
  Remove-Item Env:\MESHFS_SECRET_KEY

  $envPath = "C:\ProgramData\PodMesh\windows-mount.env"
  Set-Content -Path $envPath -Value "MESHFS_ACCESS_KEY=<S3_ACCESS_KEY>" -Encoding Ascii
  $acl = New-Object System.Security.AccessControl.FileSecurity; $acl.SetAccessRuleProtection($true, $false); $acl.SetOwner([System.Security.Principal.SecurityIdentifier]::new("S-1-5-32-544")); foreach ($s in @("S-1-5-18","S-1-5-32-544")) { $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule([System.Security.Principal.SecurityIdentifier]::new($s), "FullControl", "Allow"))) }; Set-Acl -LiteralPath $envPath -AclObject $acl

  & "C:\Program Files\PodMesh\podmesh-windows-mount.exe" install-global Z: http://<MESHFS_S3_HOST>:9000 meshfs-default
  schtasks /Run /TN "PodMesh-MeshFS-Drive"
  ```

---

## 2. Graceful Unmount & Zero Data Loss Guarantee

Never run `taskkill /F /IM rclone.exe` while writes are in flight. Always use:
```powershell
& "C:\Program Files\PodMesh\podmesh-windows-mount.exe" unmount Z: [--global]
```
This command:
1. Signals the `supervise` watchdog loop for that drive to stop restarting.
2. Authenticates against the drive's loopback RC endpoint (`127.0.0.1:5572/vfs/stats` for `Z:`) using the CSPRNG token file until `uploadsInProgress == 0` and `uploadsQueued == 0` (or emits `podmesh-windows-stranded-cache.json` without wiping dirty cache extents if drain times out).
3. Sends an authenticated `POST /core/quit` to flush and detach the WinFsp volume cleanly.
