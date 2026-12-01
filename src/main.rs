// SPDX-License-Identifier: AGPL-3.0-or-later
// PodMesh Windows Native Drive Mount Utility (podmesh-windows-mount v2.5.3)
// Native WinFsp FUSE Drive Mount Utility (Z:\) for Windows 11 / Windows Server

#![forbid(unsafe_code)]

use std::collections::hash_map::RandomState;
use std::env;
use std::fs::{self, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

pub const RC_ADDR: &str = "127.0.0.1:5572";
pub const RC_BASE_PORT: u16 = 5572;
pub const RC_USER: &str = "podmesh";
pub const DEFAULT_VFS_CACHE_MAX_SIZE: &str = "10G";

fn print_banner() {
    println!("========================================================");
    println!("  PodMesh Windows Native Drive Mount Utility v2.5.3");
    println!("  4 MiB BLAKE3 CAS Engine + WinFsp FUSE (Userland-First)");
    println!("========================================================");
}

pub fn normalize_drive_letter(drive: &str) -> char {
    drive
        .trim()
        .trim_end_matches([':', '\\', '/'])
        .chars()
        .next()
        .filter(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_uppercase())
        .unwrap_or('Z')
}

pub fn normalize_drive_spec(drive: &str) -> String {
    format!("{}:", normalize_drive_letter(drive))
}

pub fn is_drive_arg(arg: &str) -> bool {
    let b = arg.trim().as_bytes();
    (b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
        || (b.len() == 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && (b[2] == b'\\' || b[2] == b'/'))
}

pub fn rc_addr_for_drive(drive: &str) -> String {
    if let Ok(custom) = env::var("PODMESH_RC_ADDR") {
        if !custom.trim().is_empty() {
            return custom.trim().to_string();
        }
    }
    let letter = normalize_drive_letter(drive);
    if letter == 'Z' {
        RC_ADDR.to_string()
    } else {
        let offset = (b'Z'.saturating_sub(letter as u8)) as u16;
        format!("127.0.0.1:{}", RC_BASE_PORT + offset)
    }
}

pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(n & 0x3f) as usize] as char);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push('=');
    }
    out
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

pub fn decode_chunked_body_bytes(raw_body: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut rest = raw_body;
    loop {
        let Some(crlf_pos) = find_subslice(rest, b"\r\n") else {
            return Err("truncated chunked HTTP response (missing chunk-size CRLF)".to_string());
        };
        let size_line = std::str::from_utf8(&rest[..crlf_pos])
            .map_err(|_| "invalid UTF-8 in chunk size header".to_string())?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .map_err(|_| format!("invalid hexadecimal chunk size '{}'", size_hex))?;
        let after_size = &rest[crlf_pos + 2..];
        if chunk_len == 0 {
            if after_size.starts_with(b"\r\n") || find_subslice(after_size, b"\r\n\r\n").is_some()
            {
                return Ok(out);
            }
            return Err(
                "truncated chunked HTTP response (missing terminating trailer blank line)"
                    .to_string(),
            );
        }
        let needed = chunk_len
            .checked_add(2)
            .ok_or_else(|| "chunk length overflow in chunked HTTP response".to_string())?;
        if after_size.len() < needed {
            return Err(format!(
                "truncated chunked HTTP response (expected {} chunk bytes + CRLF, got {})",
                chunk_len,
                after_size.len()
            ));
        }
        if &after_size[chunk_len..needed] != b"\r\n" {
            return Err("malformed chunked HTTP response (missing chunk data CRLF)".to_string());
        }
        out.extend_from_slice(&after_size[..chunk_len]);
        rest = &after_size[needed..];
    }
}

#[derive(Debug, Clone, PartialEq)]
enum StrictJson {
    Null,
    Bool(bool),
    UInt(u64),
    NumberOther,
    Str(String),
    Arr(Vec<StrictJson>),
    Obj(Vec<(String, StrictJson)>),
}

struct JsonCursor<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> JsonCursor<'a> {
    fn skip_ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\r' | b'\n') {
            self.i += 1;
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<StrictJson, String> {
        if depth > 64 {
            return Err("JSON nesting depth exceeded".to_string());
        }
        self.skip_ws();
        let Some(&ch) = self.b.get(self.i) else {
            return Err("unexpected EOF in JSON value".to_string());
        };
        match ch {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(StrictJson::Str),
            b't' => {
                if self.b.get(self.i..self.i + 4) == Some(b"true") {
                    self.i += 4;
                    Ok(StrictJson::Bool(true))
                } else {
                    Err("invalid JSON literal".to_string())
                }
            }
            b'f' => {
                if self.b.get(self.i..self.i + 5) == Some(b"false") {
                    self.i += 5;
                    Ok(StrictJson::Bool(false))
                } else {
                    Err("invalid JSON literal".to_string())
                }
            }
            b'n' => {
                if self.b.get(self.i..self.i + 4) == Some(b"null") {
                    self.i += 4;
                    Ok(StrictJson::Null)
                } else {
                    Err("invalid JSON literal".to_string())
                }
            }
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(format!("unexpected JSON byte 0x{:02x}", ch)),
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.b.get(self.i) != Some(&b'"') {
            return Err("expected JSON string".to_string());
        }
        self.i += 1;
        let mut out = Vec::new();
        while self.i < self.b.len() {
            let c = self.b[self.i];
            self.i += 1;
            match c {
                b'"' => {
                    return String::from_utf8(out)
                        .map_err(|_| "invalid UTF-8 in JSON string".to_string());
                }
                b'\\' => {
                    let Some(&esc) = self.b.get(self.i) else {
                        return Err("truncated JSON string escape".to_string());
                    };
                    self.i += 1;
                    match esc {
                        b'"' | b'\\' | b'/' => out.push(esc),
                        b'b' => out.push(0x08),
                        b'f' => out.push(0x0c),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            let Some(hex) = self.b.get(self.i..self.i + 4) else {
                                return Err("truncated \\uXXXX escape in JSON".to_string());
                            };
                            let hex_s = std::str::from_utf8(hex)
                                .map_err(|_| "invalid hex in \\uXXXX".to_string())?;
                            let code = u16::from_str_radix(hex_s, 16)
                                .map_err(|_| "invalid hex digits in \\uXXXX".to_string())?;
                            self.i += 4;
                            let ch = char::from_u32(code as u32).unwrap_or('\u{FFFD}');
                            let mut ubuf = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut ubuf).as_bytes());
                        }
                        _ => return Err("invalid JSON escape character".to_string()),
                    }
                }
                0x00..=0x1f => return Err("unescaped control character in JSON string".to_string()),
                other => out.push(other),
            }
        }
        Err("unterminated JSON string".to_string())
    }

    fn parse_number(&mut self) -> Result<StrictJson, String> {
        let start = self.i;
        let mut negative = false;
        if self.b.get(self.i) == Some(&b'-') {
            negative = true;
            self.i += 1;
        }
        let digit_start = self.i;
        while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
            self.i += 1;
        }
        if self.i == digit_start {
            return Err("invalid JSON number".to_string());
        }
        if self.i - digit_start > 1 && self.b[digit_start] == b'0' {
            return Err("leading zero in JSON number".to_string());
        }
        let mut is_float = false;
        if self.b.get(self.i) == Some(&b'.') {
            is_float = true;
            self.i += 1;
            let frac_start = self.i;
            while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                self.i += 1;
            }
            if self.i == frac_start {
                return Err("truncated JSON fraction".to_string());
            }
        }
        if matches!(self.b.get(self.i), Some(b'e' | b'E')) {
            is_float = true;
            self.i += 1;
            if matches!(self.b.get(self.i), Some(b'+' | b'-')) {
                self.i += 1;
            }
            let exp_start = self.i;
            while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                self.i += 1;
            }
            if self.i == exp_start {
                return Err("truncated JSON exponent".to_string());
            }
        }
        let s = std::str::from_utf8(&self.b[start..self.i])
            .map_err(|_| "invalid UTF-8 in JSON number".to_string())?;
        if !negative && !is_float {
            let n = s
                .parse::<u64>()
                .map_err(|_| "JSON integer overflow".to_string())?;
            Ok(StrictJson::UInt(n))
        } else {
            let _ = s
                .parse::<f64>()
                .map_err(|_| "invalid JSON number".to_string())?;
            Ok(StrictJson::NumberOther)
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<StrictJson, String> {
        self.i += 1;
        self.skip_ws();
        let mut items = Vec::new();
        if self.b.get(self.i) == Some(&b']') {
            self.i += 1;
            return Ok(StrictJson::Arr(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.b.get(self.i) {
                Some(b',') => {
                    self.i += 1;
                }
                Some(b']') => {
                    self.i += 1;
                    return Ok(StrictJson::Arr(items));
                }
                _ => return Err("unterminated JSON array".to_string()),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<StrictJson, String> {
        self.i += 1;
        self.skip_ws();
        let mut entries = Vec::new();
        if self.b.get(self.i) == Some(&b'}') {
            self.i += 1;
            return Ok(StrictJson::Obj(entries));
        }
        loop {
            self.skip_ws();
            let k = self.parse_string()?;
            self.skip_ws();
            if self.b.get(self.i) != Some(&b':') {
                return Err("expected ':' in JSON object".to_string());
            }
            self.i += 1;
            let v = self.parse_value(depth)?;
            entries.push((k, v));
            self.skip_ws();
            match self.b.get(self.i) {
                Some(b',') => {
                    self.i += 1;
                }
                Some(b'}') => {
                    self.i += 1;
                    return Ok(StrictJson::Obj(entries));
                }
                _ => return Err("unterminated JSON object".to_string()),
            }
        }
    }
}

fn parse_strict_json_document(input: &str) -> Result<StrictJson, String> {
    let mut cur = JsonCursor {
        b: input.as_bytes(),
        i: 0,
    };
    let val = cur.parse_value(0)?;
    cur.skip_ws();
    if cur.i != cur.b.len() {
        return Err("trailing garbage after JSON document".to_string());
    }
    Ok(val)
}

fn obj_get<'a>(entries: &'a [(String, StrictJson)], key: &str) -> Option<&'a StrictJson> {
    entries.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v)
}

pub fn vfs_stats_confirm_clean_drain(body: &str) -> Result<bool, String> {
    let doc = parse_strict_json_document(body)?;
    let StrictJson::Obj(top_entries) = doc else {
        return Err("top-level /vfs/stats payload is not a JSON object".to_string());
    };
    if let Some(err_val) = obj_get(&top_entries, "errors") {
        match err_val {
            StrictJson::UInt(0) => {}
            StrictJson::UInt(_) | StrictJson::NumberOther => return Ok(false),
            _ => return Err("invalid type for top-level errors field in /vfs/stats".to_string()),
        }
    }
    let Some(StrictJson::Obj(disk_cache)) = obj_get(&top_entries, "diskCache") else {
        return Err("missing or non-object diskCache in /vfs/stats payload".to_string());
    };
    let Some(&StrictJson::UInt(uploads_in_progress)) = obj_get(disk_cache, "uploadsInProgress")
    else {
        return Err(
            "missing or non-uint64 diskCache.uploadsInProgress in /vfs/stats".to_string(),
        );
    };
    let Some(&StrictJson::UInt(uploads_queued)) = obj_get(disk_cache, "uploadsQueued") else {
        return Err("missing or non-uint64 diskCache.uploadsQueued in /vfs/stats".to_string());
    };
    let Some(&StrictJson::UInt(errored_files)) = obj_get(disk_cache, "erroredFiles") else {
        return Err("missing or non-uint64 diskCache.erroredFiles in /vfs/stats".to_string());
    };
    if let Some(oos) = obj_get(disk_cache, "outOfSpace") {
        match oos {
            StrictJson::Bool(false) => {}
            StrictJson::Bool(true) => return Ok(false),
            _ => return Err("invalid type for diskCache.outOfSpace in /vfs/stats".to_string()),
        }
    }
    Ok(uploads_in_progress == 0 && uploads_queued == 0 && errored_files == 0)
}

pub fn resolve_powershell_bin() -> PathBuf {
    PathBuf::from("C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe")
}

pub fn http_request(
    method: &str,
    url: &str,
    basic_auth: Option<(&str, &str)>,
    timeout: Duration,
) -> Result<(u16, String), String> {
    let rest = url
        .trim()
        .strip_prefix("http://")
        .ok_or_else(|| format!("unsupported URL scheme (expected http://): {}", url))?;
    let (host_port, path) = match rest.split_once('/') {
        Some((hp, p)) => (hp, format!("/{}", p)),
        None => (rest, "/".to_string()),
    };
    if method.contains(['\r', '\n'])
        || host_port.contains(['\r', '\n'])
        || path.contains(['\r', '\n'])
    {
        return Err("invalid CR/LF characters in HTTP request target".to_string());
    }
    let host_port_with_default = if host_port.starts_with('[') {
        if host_port.contains("]:") {
            host_port.to_string()
        } else {
            format!("{}:80", host_port)
        }
    } else if host_port.contains(':') {
        host_port.to_string()
    } else {
        format!("{}:80", host_port)
    };
    let addr = host_port_with_default
        .to_socket_addrs()
        .map_err(|e| format!("unable to resolve {}: {}", host_port_with_default, e))?
        .next()
        .ok_or_else(|| format!("no socket address resolved for {}", host_port_with_default))?;

    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("connection to {} failed: {}", addr, e))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| format!("failed setting read timeout on {}: {}", addr, e))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|e| format!("failed setting write timeout on {}: {}", addr, e))?;

    let auth_header = match basic_auth {
        Some((user, pass)) => {
            let token = base64_encode(format!("{}:{}", user, pass).as_bytes());
            format!("Authorization: Basic {}\r\n", token)
        }
        None => String::new(),
    };
    let req = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: podmesh-windows-mount/2.5.3\r\nAccept: */*\r\n{}Content-Length: 0\r\nConnection: close\r\n\r\n",
        method, path, host_port, auth_header
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("failed sending HTTP request to {}: {}", addr, e))?;
    stream
        .flush()
        .map_err(|e| format!("failed flushing HTTP request to {}: {}", addr, e))?;

    const MAX_HTTP_RESPONSE_BYTES: usize = 256 * 1024;
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > MAX_HTTP_RESPONSE_BYTES {
                    return Err(format!(
                        "HTTP response from {} exceeded {} byte safety cap",
                        addr, MAX_HTTP_RESPONSE_BYTES
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("failed reading HTTP response from {}: {}", addr, e)),
        }
    }

    let (head_bytes, raw_body_bytes) = if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
        (&buf[..pos], &buf[pos + 4..])
    } else if let Some(pos) = find_subslice(&buf, b"\n\n") {
        (&buf[..pos], &buf[pos + 2..])
    } else {
        return Err(format!(
            "incomplete HTTP response from {} (missing header terminator)",
            addr
        ));
    };

    let head = std::str::from_utf8(head_bytes)
        .map_err(|_| format!("non-UTF-8 HTTP response headers from {}", addr))?;
    let status_line = head.lines().next().unwrap_or("");
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed HTTP status line from {}: {}", addr, status_line))?;

    let mut is_chunked = false;
    let mut content_length: Option<usize> = None;
    for line in head.lines().skip(1) {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("transfer-encoding:") && lower.contains("chunked") {
            is_chunked = true;
        } else if let Some(val) = lower.strip_prefix("content-length:") {
            let parsed = val.trim().parse::<usize>().map_err(|_| {
                format!(
                    "malformed Content-Length header from {}: {}",
                    addr,
                    line.trim()
                )
            })?;
            content_length = Some(parsed);
        }
    }

    let decoded_bytes = if is_chunked {
        decode_chunked_body_bytes(raw_body_bytes)?
    } else if let Some(expected_len) = content_length {
        if raw_body_bytes.len() < expected_len {
            return Err(format!(
                "truncated HTTP response body from {} (expected {} bytes per Content-Length, got {})",
                addr,
                expected_len,
                raw_body_bytes.len()
            ));
        }
        raw_body_bytes[..expected_len].to_vec()
    } else {
        raw_body_bytes.to_vec()
    };

    let decoded_body = String::from_utf8_lossy(&decoded_bytes).trim().to_string();
    Ok((code, decoded_body))
}

pub fn build_windows_lock_file_acl_script(path: &Path, include_current_user: bool) -> String {
    let escaped_path = path.to_string_lossy().replace('\'', "''");
    let owner_stmt = if include_current_user {
        "$acl.SetOwner($me)"
    } else {
        "$acl.SetOwner($adminSid)"
    };
    let current_user_rule = if include_current_user {
        "; if ($me.Value -ne 'S-1-5-18' -and $me.Value -ne 'S-1-5-32-544') { $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($me, [System.Security.AccessControl.FileSystemRights]::FullControl, [System.Security.AccessControl.AccessControlType]::Allow))) }"
    } else {
        ""
    };
    format!(
        "$ErrorActionPreference = 'Stop'; $p = '{}'; $id = [System.Security.Principal.WindowsIdentity]::GetCurrent(); $me = $id.User; $sysSid = New-Object System.Security.Principal.SecurityIdentifier('S-1-5-18'); $adminSid = New-Object System.Security.Principal.SecurityIdentifier('S-1-5-32-544'); $acl = New-Object System.Security.AccessControl.FileSecurity; $acl.SetAccessRuleProtection($true, $false); $acl.Access | ForEach-Object {{ [void]$acl.RemoveAccessRuleSpecific($_) }}; {}; $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($sysSid, [System.Security.AccessControl.FileSystemRights]::FullControl, [System.Security.AccessControl.AccessControlType]::Allow))); $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($adminSid, [System.Security.AccessControl.FileSystemRights]::FullControl, [System.Security.AccessControl.AccessControlType]::Allow))){}; Set-Acl -LiteralPath $p -AclObject $acl",
        escaped_path, owner_stmt, current_user_rule
    )
}

pub fn build_windows_lock_directory_acl_script(dir: &Path, include_current_user: bool) -> String {
    let escaped_dir = dir.to_string_lossy().replace('\'', "''");
    let owner_stmt = if include_current_user {
        "$acl.SetOwner($me)"
    } else {
        "$acl.SetOwner($adminSid)"
    };
    let current_user_rule = if include_current_user {
        "; if ($me.Value -ne 'S-1-5-18' -and $me.Value -ne 'S-1-5-32-544') { $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($me, [System.Security.AccessControl.FileSystemRights]::FullControl, $inh, $prop, [System.Security.AccessControl.AccessControlType]::Allow))) }"
    } else {
        ""
    };
    format!(
        "$ErrorActionPreference = 'Stop'; $p = '{}'; $id = [System.Security.Principal.WindowsIdentity]::GetCurrent(); $me = $id.User; $sysSid = New-Object System.Security.Principal.SecurityIdentifier('S-1-5-18'); $adminSid = New-Object System.Security.Principal.SecurityIdentifier('S-1-5-32-544'); $inh = [System.Security.AccessControl.InheritanceFlags]'ContainerInherit,ObjectInherit'; $prop = [System.Security.AccessControl.PropagationFlags]::None; $acl = New-Object System.Security.AccessControl.DirectorySecurity; $acl.SetAccessRuleProtection($true, $false); $acl.Access | ForEach-Object {{ [void]$acl.RemoveAccessRuleSpecific($_) }}; {}; $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($sysSid, [System.Security.AccessControl.FileSystemRights]::FullControl, $inh, $prop, [System.Security.AccessControl.AccessControlType]::Allow))); $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($adminSid, [System.Security.AccessControl.FileSystemRights]::FullControl, $inh, $prop, [System.Security.AccessControl.AccessControlType]::Allow))){}; Set-Acl -LiteralPath $p -AclObject $acl",
        escaped_dir, owner_stmt, current_user_rule
    )
}

pub fn build_windows_acl_check_script(path: &Path, global_mode: bool) -> String {
    let escaped_path = path.to_string_lossy().replace('\'', "''");
    let user_allow_clause = if global_mode {
        ""
    } else {
        "$me = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value; if (-not [string]::IsNullOrEmpty($me) -and ($allowed -notcontains $me)) { $allowed += $me }; "
    };
    format!(
        "$ErrorActionPreference = 'Stop'; [Console]::OutputEncoding = [System.Text.Encoding]::UTF8; $p = '{}'; $acl = Get-Acl -LiteralPath $p; $allowed = @('S-1-5-18','S-1-5-32-544'); {}$ownerSid = try {{ $acl.GetOwner([System.Security.Principal.SecurityIdentifier]).Value }} catch {{ $acl.Owner }}; if ([string]::IsNullOrEmpty($ownerSid) -or ($allowed -notcontains $ownerSid)) {{ [Console]::Out.Write($ownerSid); exit 11 }}; $allowCount = 0; foreach ($ace in $acl.Access) {{ if ($ace.AccessControlType -eq [System.Security.AccessControl.AccessControlType]::Allow) {{ $allowCount += 1; $sid = try {{ $ace.IdentityReference.Translate([System.Security.Principal.SecurityIdentifier]).Value }} catch {{ $ace.IdentityReference.Value }}; if ([string]::IsNullOrEmpty($sid) -or ($allowed -notcontains $sid)) {{ [Console]::Out.Write($sid); exit 10 }} }} }}; if ($allowCount -eq 0) {{ [Console]::Out.Write('EMPTY_ALLOW_DACL'); exit 12 }}; exit 0",
        escaped_path, user_allow_clause
    )
}

pub fn is_lockable_podmesh_parent(dir: &Path) -> bool {
    if dir.as_os_str().is_empty() || dir.parent().is_none() {
        return false;
    }
    let normalized = dir
        .to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase();
    if normalized.len() <= 2 && normalized.ends_with(':') {
        return false;
    }
    !matches!(
        normalized.as_str(),
        "" | "."
            | ".."
            | "\\tmp"
            | "\\var"
            | "\\var\\tmp"
            | "\\etc"
            | "\\usr"
            | "\\home"
            | "c:\\windows"
            | "c:\\windows\\system32"
            | "c:\\windows\\temp"
            | "c:\\programdata"
            | "c:\\program files"
            | "c:\\program files (x86)"
            | "c:\\users"
    )
}

pub fn lock_windows_directory_acl(dir: &Path, include_current_user: bool) -> Result<(), String> {
    fs::create_dir_all(dir)
        .map_err(|e| format!("failed creating directory {}: {}", dir.display(), e))?;
    #[cfg(windows)]
    {
        let ps_script = build_windows_lock_directory_acl_script(dir, include_current_user);
        let mut cmd = Command::new(resolve_powershell_bin());
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &ps_script,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
        let out = cmd.output().map_err(|e| {
            format!(
                "failed invoking powershell.exe DirectorySecurity lock on {}: {}",
                dir.display(),
                e
            )
        })?;
        if !out.status.success() {
            return Err(format!(
                "SECURITY VIOLATION: failed locking Windows directory ACL on {}: {}",
                dir.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = include_current_user;
    }
    Ok(())
}

pub fn lock_windows_file_acl(path: &Path, include_current_user: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        let ps_script = build_windows_lock_file_acl_script(path, include_current_user);
        let mut cmd = Command::new(resolve_powershell_bin());
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &ps_script,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
        let out = cmd.output().map_err(|e| {
            format!(
                "failed invoking powershell.exe FileSecurity lock on {}: {}",
                path.display(),
                e
            )
        })?;
        if !out.status.success() {
            return Err(format!(
                "SECURITY VIOLATION: failed locking Windows file ACL on {}: {}",
                path.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (path, include_current_user);
    }
    Ok(())
}

pub fn validate_windows_file_acl(path: &Path, global_mode: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        let ps_script = build_windows_acl_check_script(path, global_mode);
        let mut cmd = Command::new(resolve_powershell_bin());
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &ps_script,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
        let output = cmd.output().map_err(|e| {
            format!(
                "SECURITY VIOLATION: unable to verify Windows ACL on {}: {}",
                path.display(),
                e
            )
        })?;
        let mode_desc = if global_mode {
            "Global mode allowlist {S-1-5-18, S-1-5-32-544}"
        } else {
            "Userland mode allowlist {S-1-5-18, S-1-5-32-544, CurrentUser}"
        };
        if output.status.code() == Some(11) {
            let owner_sid = String::from_utf8_lossy(&output.stdout).trim().to_string();
            return Err(format!(
                "SECURITY VIOLATION: file {} has unauthorized Windows Owner SID {} (violates strict {})",
                path.display(),
                owner_sid,
                mode_desc
            ));
        }
        if output.status.code() == Some(10) {
            let sid = String::from_utf8_lossy(&output.stdout).trim().to_string();
            return Err(format!(
                "SECURITY VIOLATION: file {} grants Windows ACL Allow access to unauthorized principal {} (violates strict {})",
                path.display(),
                sid,
                mode_desc
            ));
        }
        if output.status.code() == Some(12) {
            return Err(format!(
                "SECURITY VIOLATION: file {} has an empty Allow DACL (violates strict {})",
                path.display(),
                mode_desc
            ));
        }
        if !output.status.success() {
            return Err(format!(
                "SECURITY VIOLATION: Windows ACL verification failed on {}: {}",
                path.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (path, global_mode);
    }
    Ok(())
}

pub fn validate_env_file_permissions(path: &Path, global_mode: bool) -> Result<(), String> {
    let metadata = fs::metadata(path).map_err(|e| {
        format!(
            "unable to stat secret/credential file {}: {}",
            path.display(),
            e
        )
    })?;
    #[cfg(unix)]
    {
        let _ = global_mode;
        let mode = metadata.permissions().mode() & 0o777;
        if (mode & 0o077) != 0 {
            return Err(format!(
                "SECURITY VIOLATION: credential file {} has insecure permissions {:04o}; must be 0600 or 0400 (no group/world access)",
                path.display(),
                mode
            ));
        }
    }
    #[cfg(windows)]
    {
        let _ = metadata;
        validate_windows_file_acl(path, global_mode)?;
    }
    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = (metadata, global_mode);
    }
    Ok(())
}

pub fn read_secure_env_file(path: &Path, global_mode: bool) -> Result<String, String> {
    validate_env_file_permissions(path, global_mode)?;
    fs::read_to_string(path)
        .map_err(|e| format!("failed to read credential file {}: {}", path.display(), e))
}

pub fn staging_tmp_path_for(target: &Path) -> PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new(""));
    let fname = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "podmesh-secret".to_string());
    let tmp_name = format!(".{}.{}.tmp", fname, std::process::id());
    if parent.as_os_str().is_empty() {
        PathBuf::from(tmp_name)
    } else {
        parent.join(tmp_name)
    }
}

fn prepare_locked_parent_dir(target: &Path, include_current_user: bool) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed creating parent directory {}: {}",
                    parent.display(),
                    e
                )
            })?;
            if is_lockable_podmesh_parent(parent) {
                lock_windows_directory_acl(parent, include_current_user)?;
                #[cfg(unix)]
                {
                    fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).map_err(
                        |e| {
                            format!(
                                "failed restricting permissions on directory {}: {}",
                                parent.display(),
                                e
                            )
                        },
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn create_locked_empty_staging_file(
    target: &Path,
    include_current_user: bool,
) -> Result<PathBuf, String> {
    prepare_locked_parent_dir(target, include_current_user)?;
    let tmp_path = staging_tmp_path_for(target);
    let _ = fs::remove_file(&tmp_path);
    #[cfg(unix)]
    {
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp_path)
            .map_err(|e| {
                format!(
                    "failed creating staging secret file {}: {}",
                    tmp_path.display(),
                    e
                )
            })?;
    }
    #[cfg(not(unix))]
    {
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)
            .map_err(|e| {
                format!(
                    "failed creating staging secret file {}: {}",
                    tmp_path.display(),
                    e
                )
            })?;
    }
    if let Err(e) = lock_windows_file_acl(&tmp_path, include_current_user) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(tmp_path)
}

pub fn write_locked_secret_bytes(
    target: &Path,
    data: &[u8],
    global_mode: bool,
) -> Result<(), String> {
    let tmp_path = create_locked_empty_staging_file(target, !global_mode)?;
    let write_res = (|| -> Result<(), String> {
        let mut f = OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&tmp_path)
            .map_err(|e| {
                format!(
                    "failed opening locked staging file {}: {}",
                    tmp_path.display(),
                    e
                )
            })?;
        f.write_all(data).map_err(|e| {
            format!(
                "failed writing secret material to {}: {}",
                tmp_path.display(),
                e
            )
        })?;
        f.sync_all().map_err(|e| {
            format!(
                "failed flushing staging secret file {}: {}",
                tmp_path.display(),
                e
            )
        })
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed atomically replacing secret file {} -> {}: {}",
            tmp_path.display(),
            target.display(),
            e
        ));
    }
    if let Err(e) = validate_env_file_permissions(target, global_mode) {
        let _ = fs::remove_file(target);
        return Err(e);
    }
    Ok(())
}

pub fn build_dpapi_protect_script(path: &Path, is_global_machine_scope: bool) -> String {
    let escaped_path = path.to_string_lossy().replace('\'', "''");
    let scope = if is_global_machine_scope {
        "LocalMachine"
    } else {
        "CurrentUser"
    };
    format!(
        "$ErrorActionPreference = 'Stop'; Add-Type -AssemblyName System.Security; $secret = $env:PODMESH_DPAPI_INPUT; $env:PODMESH_DPAPI_INPUT = $null; if ([string]::IsNullOrEmpty($secret)) {{ exit 2 }}; $raw = [System.Text.Encoding]::UTF8.GetBytes($secret); $enc = [System.Security.Cryptography.ProtectedData]::Protect($raw, $null, [System.Security.Cryptography.DataProtectionScope]::{}); [System.IO.File]::WriteAllBytes('{}', $enc)",
        scope, escaped_path
    )
}

pub fn build_dpapi_unprotect_script(path: &Path, is_global_machine_scope: bool) -> String {
    let escaped_path = path.to_string_lossy().replace('\'', "''");
    if is_global_machine_scope {
        // Global Mode (Session 0 SYSTEM service): uses DataProtectionScope::LocalMachine
        // so secrets provisioned by an Administrator can be decrypted by NT AUTHORITY\SYSTEM.
        format!(
            "$ErrorActionPreference = 'Stop'; [Console]::OutputEncoding = [System.Text.Encoding]::UTF8; Add-Type -AssemblyName System.Security; $enc = [System.IO.File]::ReadAllBytes('{}'); $dec = [System.Security.Cryptography.ProtectedData]::Unprotect($enc, $null, [System.Security.Cryptography.DataProtectionScope]::LocalMachine); [Console]::Out.Write([System.Text.Encoding]::UTF8.GetString($dec))",
            escaped_path
        )
    } else {
        // Pure Userland Mode (Session 1 user token): uses DataProtectionScope::CurrentUser
        format!(
            "$ErrorActionPreference = 'Stop'; [Console]::OutputEncoding = [System.Text.Encoding]::UTF8; Add-Type -AssemblyName System.Security; $enc = [System.IO.File]::ReadAllBytes('{}'); $dec = [System.Security.Cryptography.ProtectedData]::Unprotect($enc, $null, [System.Security.Cryptography.DataProtectionScope]::CurrentUser); [Console]::Out.Write([System.Text.Encoding]::UTF8.GetString($dec))",
            escaped_path
        )
    }
}

pub fn provision_dpapi_secret_file(
    path: &Path,
    secret: &str,
    is_global_machine_scope: bool,
) -> Result<usize, String> {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return Err(
            "FAIL-CLOSED: refusing to provision an empty S3 secret key into DPAPI store."
                .to_string(),
        );
    }
    let tmp_path = create_locked_empty_staging_file(path, !is_global_machine_scope)?;
    let ps_script = build_dpapi_protect_script(&tmp_path, is_global_machine_scope);
    let mut cmd = Command::new(resolve_powershell_bin());
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        &ps_script,
    ])
    .env("PODMESH_DPAPI_INPUT", trimmed)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let output = match cmd.output() {
        Ok(o) => o,
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "failed launching powershell.exe for DPAPI Protect: {}",
                e
            ));
        }
    };
    if !output.status.success() {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "DPAPI Protect failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let meta = match fs::metadata(&tmp_path) {
        Ok(m) => m,
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "unable to stat staged DPAPI output {}: {}",
                tmp_path.display(),
                e
            ));
        }
    };
    if meta.len() == 0 {
        let _ = fs::remove_file(&tmp_path);
        return Err("DPAPI Protect produced an empty file".to_string());
    }
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed atomically replacing DPAPI file {} -> {}: {}",
            tmp_path.display(),
            path.display(),
            e
        ));
    }
    if let Err(e) = validate_env_file_permissions(path, is_global_machine_scope) {
        let _ = fs::remove_file(path);
        return Err(e);
    }
    Ok(meta.len() as usize)
}

pub fn query_dpapi_secret_file(
    path: &Path,
    is_global_machine_scope: bool,
) -> Result<Option<String>, String> {
    if !path.exists() {
        return Ok(None);
    }
    validate_env_file_permissions(path, is_global_machine_scope)?;
    let ps_script = build_dpapi_unprotect_script(path, is_global_machine_scope);
    let mut cmd = Command::new(resolve_powershell_bin());
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        &ps_script,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let output = match cmd.output() {
        Ok(o) => o,
        Err(_) => return Ok(None),
    };
    if !output.status.success() {
        return Ok(None);
    }
    let secret = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if secret.is_empty() {
        Ok(None)
    } else {
        Ok(Some(secret))
    }
}

pub fn parse_access_key_only(content: &str) -> Option<String> {
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let k = k.trim();
            if k == "MESHFS_ACCESS_KEY"
                || k == "MESHFS_S3_ACCESS_KEY"
                || k == "PODMESH_S3_ACCESS_KEY"
                || k == "AWS_ACCESS_KEY_ID"
            {
                let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
                if !val.is_empty() {
                    return Some(val);
                }
            }
        }
    }
    None
}

pub fn parse_credentials_env(content: &str) -> Option<(String, String)> {
    let mut ak = None;
    let mut sk = None;
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let k = k.trim();
            let v = v.trim().trim_matches('"').trim_matches('\'').to_string();
            if k == "MESHFS_ACCESS_KEY"
                || k == "MESHFS_S3_ACCESS_KEY"
                || k == "PODMESH_S3_ACCESS_KEY"
                || k == "AWS_ACCESS_KEY_ID"
            {
                ak = Some(v);
            } else if k == "MESHFS_SECRET_KEY"
                || k == "MESHFS_S3_SECRET_KEY"
                || k == "PODMESH_S3_SECRET_KEY"
                || k == "AWS_SECRET_ACCESS_KEY"
            {
                sk = Some(v);
            }
        }
    }
    match (ak, sk) {
        (Some(a), Some(s)) if !a.is_empty() && !s.is_empty() => Some((a, s)),
        _ => None,
    }
}

fn join_subpath_preserving_style(base: &str, segments: &[&str]) -> PathBuf {
    let trimmed = base.trim();
    let looks_windows = cfg!(windows)
        || trimmed.contains('\\')
        || (trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':');
    if looks_windows {
        let mut s = trimmed.trim_end_matches(['\\', '/']).to_string();
        for seg in segments {
            s.push('\\');
            s.push_str(seg);
        }
        PathBuf::from(s)
    } else {
        let mut p = PathBuf::from(trimmed);
        for seg in segments {
            p.push(seg);
        }
        p
    }
}

pub fn candidate_credential_paths_for_mode(is_global: bool) -> Vec<PathBuf> {
    if let Ok(custom) = env::var("PODMESH_CREDENTIALS_FILE") {
        if !custom.trim().is_empty() {
            return vec![PathBuf::from(custom.trim())];
        }
    }
    if let Ok(state_dir) = env::var("PODMESH_STATE_DIR") {
        if !state_dir.trim().is_empty() {
            return vec![PathBuf::from(state_dir.trim()).join("windows-mount.env")];
        }
    }
    let mut candidate_paths = Vec::new();
    if !is_global {
        if let Ok(appdata) = env::var("APPDATA") {
            if !appdata.trim().is_empty() {
                candidate_paths.push(
                    PathBuf::from(appdata.trim())
                        .join("PodMesh")
                        .join("windows-mount.env"),
                );
            }
        }
        if let Ok(profile) = env::var("USERPROFILE") {
            if !profile.trim().is_empty() {
                candidate_paths.push(
                    PathBuf::from(profile.trim())
                        .join(".meshfs")
                        .join("credentials.env"),
                );
            }
        }
    }
    candidate_paths.push(PathBuf::from("C:\\ProgramData\\PodMesh\\windows-mount.env"));
    candidate_paths.push(PathBuf::from("C:\\ProgramData\\PodMesh\\credentials.env"));
    candidate_paths.push(PathBuf::from("C:\\Program Files\\PodMesh\\credentials.env"));
    candidate_paths
}

pub fn candidate_credential_paths() -> Vec<PathBuf> {
    candidate_credential_paths_for_mode(false)
}

pub fn default_dpapi_secret_path(is_global: bool) -> PathBuf {
    if let Ok(custom) = env::var("PODMESH_DPAPI_FILE") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom.trim());
        }
    }
    let filename = if is_global {
        "secret-machine.dpapi"
    } else {
        "secret-user.dpapi"
    };
    if let Ok(state_dir) = env::var("PODMESH_STATE_DIR") {
        if !state_dir.trim().is_empty() {
            return PathBuf::from(state_dir.trim()).join(filename);
        }
    }
    if is_global {
        return PathBuf::from("C:\\ProgramData\\PodMesh").join(filename);
    }
    if let Ok(local_appdata) = env::var("LOCALAPPDATA") {
        if !local_appdata.trim().is_empty() {
            return join_subpath_preserving_style(&local_appdata, &["PodMesh", filename]);
        }
    }
    if let Ok(profile) = env::var("USERPROFILE") {
        if !profile.trim().is_empty() {
            return join_subpath_preserving_style(
                &profile,
                &["AppData", "Local", "PodMesh", filename],
            );
        }
    }
    let fallback_temp = env::var("TEMP").unwrap_or_else(|_| {
        if cfg!(windows) {
            "C:\\Windows\\Temp".to_string()
        } else {
            "/tmp".to_string()
        }
    });
    join_subpath_preserving_style(&fallback_temp, &["PodMesh", filename])
}

pub fn candidate_dpapi_paths(candidate_cred_paths: &[PathBuf], is_global: bool) -> Vec<PathBuf> {
    if let Ok(custom) = env::var("PODMESH_DPAPI_FILE") {
        if !custom.trim().is_empty() {
            return vec![PathBuf::from(custom.trim())];
        }
    }
    let filename = if is_global {
        "secret-machine.dpapi"
    } else {
        "secret-user.dpapi"
    };
    if let Ok(state_dir) = env::var("PODMESH_STATE_DIR") {
        if !state_dir.trim().is_empty() {
            return vec![PathBuf::from(state_dir.trim()).join(filename)];
        }
    }
    let mut out = Vec::new();
    for cred in candidate_cred_paths {
        if let Some(parent) = cred.parent() {
            let sibling = parent.join(filename);
            if !out.contains(&sibling) {
                out.push(sibling);
            }
        }
    }
    if is_global {
        let machine_default = PathBuf::from("C:\\ProgramData\\PodMesh\\secret-machine.dpapi");
        if !out.contains(&machine_default) {
            out.push(machine_default);
        }
    } else {
        if let Ok(local_appdata) = env::var("LOCALAPPDATA") {
            if !local_appdata.trim().is_empty() {
                let p = join_subpath_preserving_style(
                    &local_appdata,
                    &["PodMesh", "secret-user.dpapi"],
                );
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
        if let Ok(profile) = env::var("USERPROFILE") {
            if !profile.trim().is_empty() {
                let p = join_subpath_preserving_style(
                    &profile,
                    &["AppData", "Local", "PodMesh", "secret-user.dpapi"],
                );
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    }
    out
}

pub fn load_credentials(is_global: bool) -> Result<(String, String), String> {
    let env_ak = env::var("MESHFS_ACCESS_KEY")
        .or_else(|_| env::var("PODMESH_S3_ACCESS_KEY"))
        .or_else(|_| env::var("MESHFS_S3_ACCESS_KEY"))
        .ok()
        .filter(|s| !s.trim().is_empty());
    let env_sk = env::var("MESHFS_SECRET_KEY")
        .or_else(|_| env::var("PODMESH_S3_SECRET_KEY"))
        .or_else(|_| env::var("MESHFS_S3_SECRET_KEY"))
        .ok()
        .filter(|s| !s.trim().is_empty());

    load_credentials_from_sources(
        env_ak,
        env_sk,
        &candidate_credential_paths_for_mode(is_global),
        is_global,
        true,
    )
}

pub fn load_credentials_from_sources(
    env_ak: Option<String>,
    env_sk: Option<String>,
    candidate_paths: &[PathBuf],
    is_global: bool,
    allow_dpapi: bool,
) -> Result<(String, String), String> {
    if let (Some(ak), Some(sk)) = (&env_ak, &env_sk) {
        return Ok((ak.clone(), sk.clone()));
    }

    let mut discovered_ak = env_ak;
    for path in candidate_paths {
        if !path.exists() {
            continue;
        }
        let content = read_secure_env_file(path, is_global)?;
        if let Some((a, s)) = parse_credentials_env(&content) {
            return Ok((a, s));
        }
        if discovered_ak.is_none() {
            discovered_ak = parse_access_key_only(&content);
        }
    }

    if allow_dpapi {
        if let Some(ref access_key) = discovered_ak {
            for dpapi_path in candidate_dpapi_paths(candidate_paths, is_global) {
                if let Some(dpapi_sk) = query_dpapi_secret_file(&dpapi_path, is_global)? {
                    return Ok((access_key.clone(), dpapi_sk));
                }
            }
        }
    }

    Err(
        "FAIL-CLOSED: No valid S3 credentials found in environment variables, DPAPI store, or restricted credential files (`%APPDATA%\\PodMesh\\windows-mount.env`, `C:\\ProgramData\\PodMesh\\windows-mount.env`). Refusing to start with default/fallback keys."
            .to_string(),
    )
}

pub fn generate_random_rc_token() -> String {
    let mut bytes = [0u8; 16];
    #[cfg(unix)]
    let filled = {
        let mut ok = false;
        if let Ok(mut f) = File::open("/dev/urandom") {
            if f.read_exact(&mut bytes).is_ok() {
                ok = true;
            }
        }
        ok
    };
    #[cfg(not(unix))]
    let filled = false;

    if !filled {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let pid = std::process::id();

        // Each fresh thread initializes its thread-local RandomState via the OS CSPRNG
        // (BCryptGenRandom on Windows), yielding 128 bits of OS-seeded entropy without unsafe.
        let v1 = thread::spawn(move || {
            let mut h = RandomState::new().build_hasher();
            h.write_u64(now);
            h.write_u32(pid);
            h.finish()
        })
        .join()
        .unwrap_or_else(|_| {
            let mut h = RandomState::new().build_hasher();
            h.write_u64(now);
            h.finish()
        });

        let v2 = thread::spawn(move || {
            let mut h = RandomState::new().build_hasher();
            h.write_u64(now.wrapping_mul(6364136223846793005));
            h.write_u32(pid ^ 0xa5a5_5a5a);
            h.finish()
        })
        .join()
        .unwrap_or_else(|_| {
            let mut h = RandomState::new().build_hasher();
            h.write_u64(now ^ 0x5555_aaaa_5555_aaaa);
            h.finish()
        });

        bytes[..8].copy_from_slice(&v1.to_le_bytes());
        bytes[8..].copy_from_slice(&v2.to_le_bytes());
    }
    let mut hex = String::with_capacity(32);
    for b in &bytes {
        hex.push_str(&format!("{:02x}", b));
    }
    hex
}

pub fn resolve_rc_token_file_path(
    drive: &str,
    is_global: bool,
    custom_token_file: Option<&str>,
    state_dir: Option<&str>,
    local_appdata: Option<&str>,
    userprofile: Option<&str>,
    temp_dir: Option<&str>,
) -> PathBuf {
    if let Some(custom) = custom_token_file.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(custom);
    }
    let letter = normalize_drive_letter(drive);
    let token_filename = if is_global {
        if letter == 'Z' {
            "rc-global.token".to_string()
        } else {
            format!("rc-global-{}.token", letter)
        }
    } else if letter == 'Z' {
        "rc-windows.token".to_string()
    } else {
        format!("rc-windows-{}.token", letter)
    };

    if let Some(dir) = state_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return join_subpath_preserving_style(dir, &[&token_filename]);
    }

    if !is_global {
        if let Some(la) = local_appdata.map(str::trim).filter(|s| !s.is_empty()) {
            return join_subpath_preserving_style(la, &["PodMesh", &token_filename]);
        }
        if let Some(up) = userprofile.map(str::trim).filter(|s| !s.is_empty()) {
            return join_subpath_preserving_style(
                up,
                &["AppData", "Local", "PodMesh", &token_filename],
            );
        }
        let base = temp_dir
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(if cfg!(windows) {
                "C:\\Windows\\Temp"
            } else {
                "/tmp"
            });
        return join_subpath_preserving_style(base, &["PodMesh", &token_filename]);
    }

    #[cfg(windows)]
    {
        join_subpath_preserving_style("C:\\ProgramData\\PodMesh", &[&token_filename])
    }
    #[cfg(not(windows))]
    {
        let base = temp_dir
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("/tmp");
        PathBuf::from(base).join(format!("podmesh-{}", token_filename))
    }
}

pub fn rc_token_file_path_for_drive(drive: &str, is_global: bool) -> PathBuf {
    let custom = env::var("PODMESH_RC_TOKEN_FILE").ok();
    let state_dir = env::var("PODMESH_STATE_DIR").ok();
    let local_appdata = env::var("LOCALAPPDATA").ok();
    let userprofile = env::var("USERPROFILE").ok();
    let temp_dir = env::var("TEMP").ok();
    resolve_rc_token_file_path(
        drive,
        is_global,
        custom.as_deref(),
        state_dir.as_deref(),
        local_appdata.as_deref(),
        userprofile.as_deref(),
        temp_dir.as_deref(),
    )
}

pub fn read_existing_rc_pass_for_drive(
    drive: &str,
    is_global: bool,
) -> Result<Option<String>, String> {
    if let Ok(pass) = env::var("RCLONE_RC_PASS").or_else(|_| env::var("PODMESH_RC_PASS")) {
        if !pass.trim().is_empty() {
            return Ok(Some(pass.trim().to_string()));
        }
    }
    let token_path = rc_token_file_path_for_drive(drive, is_global);
    if !token_path.exists() {
        return Ok(None);
    }
    let existing = read_secure_env_file(&token_path, is_global)?;
    let trimmed = existing.trim().to_string();
    if trimmed.len() < 16 {
        return Err(format!(
            "SECURITY VIOLATION: RC token file {} is malformed or truncated (< 16 bytes)",
            token_path.display()
        ));
    }
    Ok(Some(trimmed))
}

pub fn load_or_create_rc_pass(is_global: bool) -> Result<String, String> {
    load_or_create_rc_pass_for_drive("Z:", is_global)
}

pub fn load_or_create_rc_pass_for_drive(drive: &str, is_global: bool) -> Result<String, String> {
    if let Some(existing) = read_existing_rc_pass_for_drive(drive, is_global)? {
        return Ok(existing);
    }
    let token = generate_random_rc_token();
    let token_path = rc_token_file_path_for_drive(drive, is_global);
    write_locked_secret_bytes(&token_path, token.as_bytes(), is_global)?;
    Ok(token)
}

pub fn stop_sentinel_path(drive: &str) -> PathBuf {
    let clean = normalize_drive_letter(drive);
    if let Ok(state_dir) = env::var("PODMESH_STATE_DIR") {
        if !state_dir.trim().is_empty() {
            return PathBuf::from(state_dir.trim()).join(format!("podmesh-unmount-{}.stop", clean));
        }
    }
    let base = env::var("TEMP").unwrap_or_else(|_| "C:\\Windows\\Temp".to_string());
    PathBuf::from(base).join(format!("podmesh-unmount-{}.stop", clean))
}

pub fn global_stop_sentinel_path(drive: &str) -> PathBuf {
    let clean = normalize_drive_letter(drive);
    if let Ok(state_dir) = env::var("PODMESH_STATE_DIR") {
        if !state_dir.trim().is_empty() {
            return PathBuf::from(state_dir.trim())
                .join(format!("podmesh-unmount-global-{}.stop", clean));
        }
    }
    PathBuf::from("C:\\Windows\\Temp").join(format!("podmesh-unmount-{}.stop", clean))
}

fn clear_stop_sentinels(drive: &str) {
    let _ = fs::remove_file(stop_sentinel_path(drive));
    let _ = fs::remove_file(global_stop_sentinel_path(drive));
}

fn is_stop_requested(drive: &str) -> bool {
    stop_sentinel_path(drive).exists() || global_stop_sentinel_path(drive).exists()
}

pub fn default_endpoint() -> String {
    env::var("PODMESH_S3_ENDPOINT")
        .or_else(|_| env::var("MESHFS_S3_ENDPOINT"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:9000".to_string())
}

pub fn default_bucket() -> String {
    env::var("PODMESH_S3_BUCKET")
        .or_else(|_| env::var("MESHFS_S3_BUCKET"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "meshfs-default".to_string())
}

pub fn default_vfs_cache_max_size() -> String {
    env::var("PODMESH_VFS_CACHE_MAX_SIZE")
        .or_else(|_| env::var("MESHFS_VFS_CACHE_MAX_SIZE"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_VFS_CACHE_MAX_SIZE.to_string())
}

pub fn build_rclone_args(
    drive: &str,
    endpoint: &str,
    bucket: &str,
    is_global: bool,
) -> Vec<String> {
    build_rclone_args_with_cache(
        drive,
        endpoint,
        bucket,
        is_global,
        &default_vfs_cache_max_size(),
    )
}

pub fn build_rclone_args_with_cache(
    drive: &str,
    endpoint: &str,
    bucket: &str,
    is_global: bool,
    vfs_cache_max_size: &str,
) -> Vec<String> {
    build_rclone_args_with_rc(
        drive,
        endpoint,
        bucket,
        is_global,
        vfs_cache_max_size,
        &rc_addr_for_drive(drive),
    )
}

pub fn build_rclone_args_with_rc(
    drive: &str,
    endpoint: &str,
    bucket: &str,
    is_global: bool,
    vfs_cache_max_size: &str,
    rc_addr: &str,
) -> Vec<String> {
    // SECURITY INVARIANT: S3 credentials and RC password are passed exclusively via
    // environment variables (RCLONE_S3_ACCESS_KEY_ID, RCLONE_S3_SECRET_ACCESS_KEY, and
    // RCLONE_RC_PASS) to prevent secret exposure in process command-line arguments
    // (Win32_Process.CommandLine / Get-CimInstance).
    let max_size = if vfs_cache_max_size.trim().is_empty() {
        DEFAULT_VFS_CACHE_MAX_SIZE
    } else {
        vfs_cache_max_size.trim()
    };
    let drive_spec = normalize_drive_spec(drive);
    let mut args = vec![
        "mount".to_string(),
        format!(":s3:{}", bucket),
        drive_spec,
        "--s3-provider=Other".to_string(),
        format!("--s3-endpoint={}", endpoint),
        "--s3-force-path-style=true".to_string(),
        "--s3-no-check-bucket".to_string(),
        "--s3-chunk-size=8M".to_string(),
        "--s3-upload-concurrency=2".to_string(),
        "--bwlimit=60M".to_string(),
        "--vfs-cache-mode=full".to_string(),
        format!("--vfs-cache-max-size={}", max_size),
        "--vfs-write-back=1s".to_string(),
        "--volname=MeshFS-CAS".to_string(),
        "--rc".to_string(),
        format!("--rc-addr={}", rc_addr),
        format!("--rc-user={}", RC_USER),
    ];
    if let Ok(state_dir) = env::var("PODMESH_STATE_DIR") {
        if !state_dir.trim().is_empty() {
            let cache_dir = PathBuf::from(state_dir.trim()).join("vfs-cache");
            args.push(format!("--cache-dir={}", cache_dir.display()));
        }
    }
    if is_global {
        args.push("-o".to_string());
        args.push("FileSecurity=D:P(A;;FA;;;WD)".to_string());
    }
    args
}

pub fn format_stranded_cache_receipt(
    drive: &str,
    reason: &str,
    last_stats: &str,
    timestamp_secs: u64,
) -> String {
    format!(
        "{{\n  \"schema\": \"podmesh.windows.stranded-cache.v1\",\n  \"version\": \"2.5.3\",\n  \"timestamp_unix\": {},\n  \"drive\": \"{}\",\n  \"status\": \"STRANDED_DIRTY_EXTENTS_PRESERVED\",\n  \"destructive_cache_wipe_refused\": true,\n  \"reason\": \"{}\",\n  \"last_vfs_stats\": \"{}\"\n}}\n",
        timestamp_secs,
        drive.replace('"', "\\\""),
        reason.replace('"', "\\\""),
        last_stats.replace('"', "\\\"").replace(['\n', '\r'], " ")
    )
}

fn find_rclone_bin() -> &'static str {
    if Path::new("C:\\Program Files\\PodMesh\\rclone.exe").exists() {
        "C:\\Program Files\\PodMesh\\rclone.exe"
    } else {
        "rclone.exe"
    }
}

pub fn resolve_self_bin_from_candidates(
    current_exe: Option<&Path>,
    program_files_exe_exists: bool,
) -> String {
    if let Some(exe) = current_exe {
        if exe.exists() {
            return exe.to_string_lossy().to_string();
        }
    }
    if program_files_exe_exists {
        "C:\\Program Files\\PodMesh\\podmesh-windows-mount.exe".to_string()
    } else {
        "podmesh-windows-mount.exe".to_string()
    }
}

pub fn find_self_bin() -> String {
    let cur = env::current_exe().ok();
    resolve_self_bin_from_candidates(
        cur.as_deref(),
        Path::new("C:\\Program Files\\PodMesh\\podmesh-windows-mount.exe").exists(),
    )
}

fn terminate_drive_rclone_fallback(drive: &str, rc_addr: &str) {
    let drive_spec = normalize_drive_spec(drive);
    let ps_script = format!(
        "Get-CimInstance Win32_Process -Filter \"Name='rclone.exe'\" | Where-Object {{ $_.CommandLine -like '* {} *' -or $_.CommandLine -like '*--rc-addr={}*' }} | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }}",
        drive_spec.replace('\'', "''"),
        rc_addr.replace('\'', "''")
    );
    let mut cmd = Command::new(resolve_powershell_bin());
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        &ps_script,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let _ = cmd.status();
}

pub fn scheduled_task_name(drive: &str) -> String {
    let letter = normalize_drive_letter(drive);
    if letter == 'Z' {
        "PodMesh-MeshFS-Drive".to_string()
    } else {
        format!("PodMesh-MeshFS-Drive-{}", letter)
    }
}

pub fn build_scheduled_task_command(
    self_bin: &str,
    drive: &str,
    endpoint: &str,
    bucket: &str,
    vfs_cache_max_size: &str,
    rc_addr_override: Option<&str>,
    is_global: bool,
) -> String {
    let subcmd = if is_global { "supervise" } else { "daemon" };
    let drive_spec = normalize_drive_spec(drive);
    let max_size = if vfs_cache_max_size.trim().is_empty() {
        DEFAULT_VFS_CACHE_MAX_SIZE
    } else {
        vfs_cache_max_size.trim()
    };
    let mut tr = format!(
        "\"{}\" {} {} {} {} --vfs-cache-max-size={}",
        self_bin, subcmd, drive_spec, endpoint, bucket, max_size
    );
    if let Some(rc_addr) = rc_addr_override.map(str::trim).filter(|s| !s.is_empty()) {
        tr.push_str(&format!(" --rc-addr={}", rc_addr));
    }
    if is_global {
        tr.push_str(" --global");
    }
    tr
}

#[allow(clippy::too_many_arguments)]
pub fn build_schtasks_create_args(
    user: &str,
    self_bin: &str,
    drive: &str,
    endpoint: &str,
    bucket: &str,
    vfs_cache_max_size: &str,
    rc_addr_override: Option<&str>,
    is_global: bool,
) -> Vec<String> {
    let task_name = scheduled_task_name(drive);
    let tr = build_scheduled_task_command(
        self_bin,
        drive,
        endpoint,
        bucket,
        vfs_cache_max_size,
        rc_addr_override,
        is_global,
    );
    if is_global {
        vec![
            "/Create".to_string(),
            "/RU".to_string(),
            "SYSTEM".to_string(),
            "/RL".to_string(),
            "HIGHEST".to_string(),
            "/SC".to_string(),
            "ONSTART".to_string(),
            "/TN".to_string(),
            task_name,
            "/TR".to_string(),
            tr,
            "/F".to_string(),
        ]
    } else {
        vec![
            "/Create".to_string(),
            "/RU".to_string(),
            user.to_string(),
            "/IT".to_string(),
            "/RL".to_string(),
            "LIMITED".to_string(),
            "/SC".to_string(),
            "ONLOGON".to_string(),
            "/TN".to_string(),
            task_name,
            "/TR".to_string(),
            tr,
            "/F".to_string(),
        ]
    }
}

fn main() -> ExitCode {
    let raw_args: Vec<String> = env::args().collect();
    let is_global = raw_args
        .iter()
        .any(|a| a == "--global" || a == "-g" || a == "--global-admin");

    let mut cache_max = default_vfs_cache_max_size();
    let mut rc_addr_override: Option<String> = None;
    let mut filtered_args = Vec::new();
    let mut idx = 0;
    while idx < raw_args.len() {
        let arg = &raw_args[idx];
        if arg == "--global" || arg == "-g" || arg == "--global-admin" {
            idx += 1;
            continue;
        }
        if arg == "--vfs-cache-max-size" {
            if let Some(val) = raw_args.get(idx + 1) {
                cache_max = val.clone();
                idx += 2;
                continue;
            }
        }
        if let Some(val) = arg.strip_prefix("--vfs-cache-max-size=") {
            cache_max = val.to_string();
            idx += 1;
            continue;
        }
        if arg == "--rc-addr" {
            if let Some(val) = raw_args.get(idx + 1) {
                rc_addr_override = Some(val.clone());
                idx += 2;
                continue;
            }
        }
        if let Some(val) = arg.strip_prefix("--rc-addr=") {
            rc_addr_override = Some(val.to_string());
            idx += 1;
            continue;
        }
        filtered_args.push(arg.clone());
        idx += 1;
    }
    let args = filtered_args;

    if args.len() < 2 || args[1] == "--help" || args[1] == "-h" || args[1] == "help" {
        print_banner();
        println!(
            "Usage: podmesh-windows-mount.exe <COMMAND> [DRIVE] [ENDPOINT] [BUCKET] [--vfs-cache-max-size 10G] [--rc-addr 127.0.0.1:5572] [--global|-g]"
        );
        println!();
        println!("Mount Postures:");
        println!("  Default (Recommended)   : PURE USERLAND mount inside the interactive user");
        println!("                            session (Session 1, zero Administrator elevation).");
        println!(
            "  Option --global (-g)    : GLOBAL SYSTEM mount (\\GLOBAL??\\Z:) under SYSTEM with"
        );
        println!(
            "                            FileSecurity Everyone (visible in sshd Session 0 + GUI)."
        );
        println!();
        println!("Commands:");
        println!("  mount [DRIVE] [ENDPOINT] [BUCKET]            Foreground WinFsp FUSE mount");
        println!(
            "  daemon [DRIVE] [ENDPOINT] [BUCKET]           Windowless background supervised mount"
        );
        println!(
            "  supervise [DRIVE] [ENDPOINT] [BUCKET]        Internal watchdog loop (3s backoff)"
        );
        println!(
            "  unmount [DRIVE]                              Drain VFS cache & gracefully unmount"
        );
        println!(
            "  provision-dpapi [OUTPUT_PATH]                Encrypt S3 secret via Windows DPAPI"
        );
        println!(
            "  verify-dpapi [DPAPI_PATH]                    Verify DPAPI blob decryption scope"
        );
        println!(
            "  install-userland [DRIVE] [ENDPOINT] [BUCKET] Configure Pure Userland auto-start"
        );
        println!(
            "  install-global [DRIVE] [ENDPOINT] [BUCKET]   Configure Global SYSTEM auto-start"
        );
        println!(
            "  status [DRIVE] [ENDPOINT]                    Verify MeshFS Gateway & VFS RC health"
        );
        return ExitCode::SUCCESS;
    }

    if args[1] == "--version" || args[1] == "-V" {
        println!("podmesh-windows-mount 2.5.3");
        return ExitCode::SUCCESS;
    }

    let def_ep = default_endpoint();
    let def_bkt = default_bucket();
    let cmd = args[1].as_str();
    match cmd {
        "provision-dpapi" => {
            let out_path = args
                .get(2)
                .map(PathBuf::from)
                .unwrap_or_else(|| default_dpapi_secret_path(is_global));
            let secret = env::var("MESHFS_SECRET_KEY")
                .or_else(|_| env::var("PODMESH_S3_SECRET_KEY"))
                .or_else(|_| env::var("MESHFS_S3_SECRET_KEY"))
                .unwrap_or_default();
            let scope_name = if is_global {
                "DataProtectionScope::LocalMachine"
            } else {
                "DataProtectionScope::CurrentUser"
            };
            match provision_dpapi_secret_file(&out_path, &secret, is_global) {
                Ok(nbytes) => {
                    println!(
                        "[+] Provisioned DPAPI secret ({}, {} encrypted bytes, ACL locked): {}",
                        scope_name,
                        nbytes,
                        out_path.display()
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("[-] {}", e);
                    ExitCode::from(1)
                }
            }
        }
        "verify-dpapi" => {
            let dpapi_path = args
                .get(2)
                .map(PathBuf::from)
                .unwrap_or_else(|| default_dpapi_secret_path(is_global));
            let scope_name = if is_global {
                "DataProtectionScope::LocalMachine"
            } else {
                "DataProtectionScope::CurrentUser"
            };
            match query_dpapi_secret_file(&dpapi_path, is_global) {
                Ok(Some(secret)) => {
                    println!(
                        "[+] DPAPI Unprotect OK (scope={}, secret_len={} bytes, file={})",
                        scope_name,
                        secret.len(),
                        dpapi_path.display()
                    );
                    ExitCode::SUCCESS
                }
                Ok(None) => {
                    eprintln!(
                        "[-] DPAPI Unprotect FAILED (scope={}, file={}): blob missing or unreadable under current DPAPI scope/identity.",
                        scope_name,
                        dpapi_path.display()
                    );
                    ExitCode::from(1)
                }
                Err(err) => {
                    eprintln!("[-] {}", err);
                    ExitCode::from(1)
                }
            }
        }
        "mount" | "daemon" | "supervise" => {
            let drive = normalize_drive_spec(args.get(2).map(|s| s.as_str()).unwrap_or("Z:"));
            let endpoint = args.get(3).map(|s| s.as_str()).unwrap_or(def_ep.as_str());
            let bucket = args.get(4).map(|s| s.as_str()).unwrap_or(def_bkt.as_str());
            let effective_rc_addr = rc_addr_override
                .clone()
                .unwrap_or_else(|| rc_addr_for_drive(&drive));
            let (access_key, secret_key) = match load_credentials(is_global) {
                Ok(creds) => creds,
                Err(err) => {
                    eprintln!("[-] {}", err);
                    return ExitCode::from(1);
                }
            };
            let rc_pass = match load_or_create_rc_pass_for_drive(&drive, is_global) {
                Ok(pass) => pass,
                Err(err) => {
                    eprintln!("[-] {}", err);
                    return ExitCode::from(1);
                }
            };

            clear_stop_sentinels(&drive);

            if cmd == "daemon" {
                print_banner();
                println!(
                    "Execution Posture   : {}",
                    if is_global {
                        "GLOBAL (\\GLOBAL??\\, visible in SSH Session 0 + GUI Session 1)"
                    } else {
                        "PURE USERLAND (Current user session, unprivileged)"
                    }
                );
                println!("Target Drive        : {}", drive);
                println!("MeshFS Gateway URL  : {}", endpoint);
                println!("Storage Bucket      : {}", bucket);
                println!("VFS Cache Ceiling   : {}", cache_max);
                println!("RC Loopback         : {}", effective_rc_addr);

                let self_bin = find_self_bin();
                let mut sup_args = vec![
                    "supervise".to_string(),
                    drive.clone(),
                    endpoint.to_string(),
                    bucket.to_string(),
                    format!("--vfs-cache-max-size={}", cache_max),
                    format!("--rc-addr={}", effective_rc_addr),
                ];
                if is_global {
                    sup_args.push("--global".to_string());
                }

                let mut command = Command::new(&self_bin);
                command
                    .args(&sup_args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());

                #[cfg(windows)]
                command.creation_flags(CREATE_NO_WINDOW);

                match command.spawn() {
                    Ok(child) => {
                        println!(
                            "[+] MeshFS FUSE Supervisor ({}) spawned windowless in background (PID: {})",
                            drive,
                            child.id()
                        );
                        return ExitCode::SUCCESS;
                    }
                    Err(e) => {
                        eprintln!("[-] Failed to spawn background supervisor: {}", e);
                        return ExitCode::from(1);
                    }
                }
            }

            let rclone_bin = find_rclone_bin();
            let rclone_args = build_rclone_args_with_rc(
                &drive,
                endpoint,
                bucket,
                is_global,
                &cache_max,
                &effective_rc_addr,
            );

            if cmd == "mount" {
                print_banner();
                println!("Target Drive        : {}", drive);
                println!("MeshFS Gateway URL  : {}", endpoint);
                println!("Storage Bucket      : {}", bucket);
                println!("VFS Cache Ceiling   : {}", cache_max);
                println!("RC Loopback         : {}", effective_rc_addr);
                println!(
                    "NT Namespace        : {}",
                    if is_global {
                        "GLOBAL (FileSecurity Everyone)"
                    } else {
                        "USERLAND (Local Logon Session)"
                    }
                );
                match Command::new(rclone_bin)
                    .args(&rclone_args)
                    .env("RCLONE_S3_ACCESS_KEY_ID", &access_key)
                    .env("RCLONE_S3_SECRET_ACCESS_KEY", &secret_key)
                    .env("RCLONE_RC_PASS", &rc_pass)
                    .status()
                {
                    Ok(s) => {
                        println!("[+] Mount process exited: {}", s);
                        ExitCode::SUCCESS
                    }
                    Err(e) => {
                        eprintln!("[-] WinFsp / rclone driver error: {}", e);
                        ExitCode::from(1)
                    }
                }
            } else {
                // "supervise": watchdog loop restarting rclone if it exits unless stop sentinel exists
                loop {
                    if is_stop_requested(&drive) {
                        clear_stop_sentinels(&drive);
                        break;
                    }
                    let mut child_cmd = Command::new(rclone_bin);
                    child_cmd
                        .args(&rclone_args)
                        .env("RCLONE_S3_ACCESS_KEY_ID", &access_key)
                        .env("RCLONE_S3_SECRET_ACCESS_KEY", &secret_key)
                        .env("RCLONE_RC_PASS", &rc_pass)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());

                    #[cfg(windows)]
                    child_cmd.creation_flags(CREATE_NO_WINDOW);

                    let _ = child_cmd.status();
                    if is_stop_requested(&drive) {
                        clear_stop_sentinels(&drive);
                        break;
                    }
                    thread::sleep(Duration::from_secs(3));
                }
                ExitCode::SUCCESS
            }
        }
        "unmount" => {
            print_banner();
            let drive = normalize_drive_spec(args.get(2).map(|s| s.as_str()).unwrap_or("Z:"));
            let effective_rc_addr = rc_addr_override
                .clone()
                .unwrap_or_else(|| rc_addr_for_drive(&drive));
            let rc_pass_opt = match read_existing_rc_pass_for_drive(&drive, is_global) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("[-] {}", err);
                    return ExitCode::from(1);
                }
            };
            let stats_url = format!("http://{}/vfs/stats", effective_rc_addr);
            let quit_url = format!("http://{}/core/quit", effective_rc_addr);

            println!("[*] Preparing graceful unmount of {}...", drive);
            let _ = fs::write(stop_sentinel_path(&drive), b"stop");
            let _ = fs::write(global_stop_sentinel_path(&drive), b"stop");

            if let Some(rc_pass) = rc_pass_opt {
                println!(
                    "[*] Checking and draining VFS writeback cache ({}/vfs/stats)...",
                    effective_rc_addr
                );
                let force_unmount = args.iter().any(|a| a == "--force");
                let mut drain_timed_out = false;
                let mut last_body = String::new();
                for i in 1..=30 {
                    match http_request(
                        "POST",
                        &stats_url,
                        Some((RC_USER, &rc_pass)),
                        Duration::from_secs(2),
                    ) {
                        Ok((200, body)) => {
                            last_body = body.clone();
                            match vfs_stats_confirm_clean_drain(&body) {
                                Ok(true) => {
                                    println!(
                                        "[+] VFS writeback cache synchronized (0 pending uploads)."
                                    );
                                    break;
                                }
                                Ok(false) => {
                                    if i == 30 {
                                        drain_timed_out = true;
                                    } else {
                                        println!(
                                            "    Waiting for VFS writeback cache flush to MeshFS ({}/30)...",
                                            i
                                        );
                                        thread::sleep(Duration::from_secs(1));
                                    }
                                }
                                Err(parse_err) => {
                                    last_body =
                                        format!("malformed_stats={}: {}", parse_err, body);
                                    if i == 30 {
                                        drain_timed_out = true;
                                    } else {
                                        eprintln!(
                                            "    [!] Incomplete /vfs/stats payload ({}/30): {}",
                                            i, parse_err
                                        );
                                        thread::sleep(Duration::from_secs(1));
                                    }
                                }
                            }
                        }
                        Ok((status_code, body)) => {
                            last_body = format!("http_status={}: {}", status_code, body);
                            if i == 30 {
                                drain_timed_out = true;
                            } else {
                                eprintln!(
                                    "    [!] Unexpected HTTP {} from /vfs/stats ({}/30); retrying...",
                                    status_code, i
                                );
                                thread::sleep(Duration::from_secs(1));
                            }
                        }
                        Err(err) => {
                            let drive_root = format!("{}\\", drive);
                            if i == 1
                                && err.starts_with("connection to ")
                                && matches!(Path::new(&drive_root).try_exists(), Ok(false))
                            {
                                break;
                            }
                            last_body = format!("rc_transport_error: {}", err);
                            if i == 30 {
                                drain_timed_out = true;
                            } else {
                                eprintln!(
                                    "    [!] /vfs/stats transport error ({}/30): {}",
                                    i, err
                                );
                                thread::sleep(Duration::from_secs(1));
                            }
                        }
                    }
                }

                if drain_timed_out {
                    let ts = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let base = env::var("PODMESH_STATE_DIR")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| env::var("TEMP").ok())
                        .unwrap_or_else(|| "C:\\Windows\\Temp".to_string());
                    let receipt_path =
                        PathBuf::from(base).join("podmesh-windows-stranded-cache.json");
                    let payload = format_stranded_cache_receipt(
                        &drive,
                        "VFS writeback drain not verified after 30s (pending/errored uploads or incomplete RC stats); local VFS cache preserved.",
                        &last_body,
                        ts,
                    );
                    let _ = fs::write(&receipt_path, payload);
                    eprintln!(
                        "[!] ERROR: VFS drain not verified! Wrote stranded cache receipt to {}.",
                        receipt_path.display()
                    );
                    if !force_unmount {
                        eprintln!(
                            "[-] Aborting unmount fail-closed so active rclone VFS writeback is not terminated prematurely (pass --force to override)."
                        );
                        return ExitCode::from(1);
                    }
                }

                let quit_ok = matches!(
                    http_request(
                        "POST",
                        &quit_url,
                        Some((RC_USER, &rc_pass)),
                        Duration::from_secs(3),
                    ),
                    Ok((200, _))
                );

                if quit_ok {
                    for _ in 0..15 {
                        if http_request(
                            "POST",
                            &stats_url,
                            Some((RC_USER, &rc_pass)),
                            Duration::from_millis(300),
                        )
                        .is_err()
                        {
                            break;
                        }
                        thread::sleep(Duration::from_millis(200));
                    }
                } else {
                    println!(
                        "[*] RC channel inactive on {}, running drive-scoped rclone cleanup for {}...",
                        effective_rc_addr, drive
                    );
                    terminate_drive_rclone_fallback(&drive, &effective_rc_addr);
                }
            } else {
                println!(
                    "[*] No provisioned RC token for {}, running drive-scoped rclone cleanup...",
                    drive
                );
                terminate_drive_rclone_fallback(&drive, &effective_rc_addr);
            }

            println!("[+] Drive {} unmounted cleanly.", drive);
            ExitCode::SUCCESS
        }
        "install-userland" => {
            print_banner();
            let drive = normalize_drive_spec(args.get(2).map(|s| s.as_str()).unwrap_or("Z:"));
            let endpoint = args.get(3).map(|s| s.as_str()).unwrap_or(def_ep.as_str());
            let bucket = args.get(4).map(|s| s.as_str()).unwrap_or(def_bkt.as_str());
            let user = env::var("USERNAME").unwrap_or_else(|_| "User".to_string());
            let self_bin = find_self_bin();
            let task_name = scheduled_task_name(&drive);
            let schtasks_args = build_schtasks_create_args(
                &user,
                &self_bin,
                &drive,
                endpoint,
                bucket,
                &cache_max,
                rc_addr_override.as_deref(),
                false,
            );

            println!(
                "[*] Registering PURE USERLAND scheduled task {} (/RL LIMITED, Logon Session of {})...",
                task_name, user
            );
            let status = Command::new("schtasks.exe").args(&schtasks_args).status();
            match status {
                Ok(s) if s.success() => {
                    println!("[+] Task {} configured in PURE USERLAND mode.", task_name);
                    ExitCode::SUCCESS
                }
                _ => {
                    eprintln!("[-] Failed to configure scheduled task.");
                    ExitCode::from(1)
                }
            }
        }
        "install-global" => {
            print_banner();
            let drive = normalize_drive_spec(args.get(2).map(|s| s.as_str()).unwrap_or("Z:"));
            let endpoint = args.get(3).map(|s| s.as_str()).unwrap_or(def_ep.as_str());
            let bucket = args.get(4).map(|s| s.as_str()).unwrap_or(def_bkt.as_str());
            let self_bin = find_self_bin();
            let task_name = scheduled_task_name(&drive);
            let schtasks_args = build_schtasks_create_args(
                "SYSTEM",
                &self_bin,
                &drive,
                endpoint,
                bucket,
                &cache_max,
                rc_addr_override.as_deref(),
                true,
            );

            println!(
                "[*] Registering GLOBAL scheduled task {} (SYSTEM + FileSecurity Everyone)...",
                task_name
            );
            println!(
                "    This mode exposes {} in both Explorer (Session 1) and SSH (Session 0).",
                drive
            );
            let status = Command::new("schtasks.exe").args(&schtasks_args).status();
            match status {
                Ok(s) if s.success() => {
                    println!("[+] Task {} configured in GLOBAL (SYSTEM) mode.", task_name);
                    ExitCode::SUCCESS
                }
                _ => {
                    eprintln!("[-] Failed (Administrator privileges required for install-global).");
                    ExitCode::from(1)
                }
            }
        }
        "status" => {
            print_banner();
            let (drive, endpoint) = match args.get(2).map(|s| s.as_str()) {
                Some(arg2) if is_drive_arg(arg2) => (
                    normalize_drive_spec(arg2),
                    args.get(3).map(|s| s.as_str()).unwrap_or(def_ep.as_str()),
                ),
                Some(arg2) => ("Z:".to_string(), arg2),
                None => ("Z:".to_string(), def_ep.as_str()),
            };
            let effective_rc_addr = rc_addr_override
                .clone()
                .unwrap_or_else(|| rc_addr_for_drive(&drive));
            let rc_pass_opt = match read_existing_rc_pass_for_drive(&drive, is_global) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("[-] {}", err);
                    return ExitCode::from(1);
                }
            };
            let health_url = format!("{}/healthz", endpoint.trim_end_matches('/'));
            let rc_stats_url = format!("http://{}/vfs/stats", effective_rc_addr);

            println!("[*] Probing MeshFS Gateway health at {}...", health_url);
            let gw_ok = match http_request("GET", &health_url, None, Duration::from_secs(3)) {
                Ok((code, body)) if (200..300).contains(&code) => {
                    println!("[+] Gateway healthy (HTTP {}): {}", code, body);
                    true
                }
                Ok((code, body)) => {
                    eprintln!("[-] Gateway returned HTTP {}: {}", code, body);
                    false
                }
                Err(e) => {
                    eprintln!("[-] Gateway unreachable: {}", e);
                    false
                }
            };

            println!(
                "[*] Probing authenticated local VFS Remote Control ({}) at {}...",
                drive, rc_stats_url
            );
            let rc_auth = rc_pass_opt.as_deref().map(|p| (RC_USER, p));
            let rc_ok = match http_request("POST", &rc_stats_url, rc_auth, Duration::from_secs(2)) {
                Ok((200, body)) => {
                    println!("[+] VFS RC authenticated OK (HTTP 200):\n{}", body);
                    true
                }
                Ok((code, body)) => {
                    eprintln!(
                        "[-] VFS RC authentication/request failed (HTTP {}): {}",
                        code, body
                    );
                    false
                }
                Err(e) => {
                    if rc_pass_opt.is_none() {
                        eprintln!(
                            "[-] VFS RC unreachable (no RC token provisioned for {}; read-only check): {}",
                            drive, e
                        );
                    } else {
                        eprintln!("[-] VFS RC unreachable: {}", e);
                    }
                    false
                }
            };

            if gw_ok && rc_ok {
                ExitCode::SUCCESS
            } else if !gw_ok {
                ExitCode::from(4)
            } else {
                ExitCode::from(3)
            }
        }
        other => {
            eprintln!("[-] Unknown command: {}", other);
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn test_rclone_args_never_expose_secrets_in_argv() {
        let args = build_rclone_args("Z:", "http://127.0.0.1:9000", "meshfs-default", true);
        assert!(args.iter().all(|a| !a.contains("secret-access-key")));
        assert!(args.iter().all(|a| !a.contains("access-key-id")));
        assert!(args.iter().all(|a| !a.contains("--rc-pass")));
    }

    #[test]
    fn test_session_1_userland_vs_session_0_global_args() {
        let userland_args =
            build_rclone_args("Z:", "http://127.0.0.1:9000", "meshfs-default", false);
        assert!(!userland_args.contains(&"FileSecurity=D:P(A;;FA;;;WD)".to_string()));

        let global_args = build_rclone_args("Z:", "http://127.0.0.1:9000", "meshfs-default", true);
        assert!(global_args.contains(&"FileSecurity=D:P(A;;FA;;;WD)".to_string()));
    }

    #[test]
    fn test_vfs_cache_max_size_and_authenticated_rc() {
        let args = build_rclone_args_with_cache(
            "Z:",
            "http://127.0.0.1:9000",
            "meshfs-default",
            false,
            "15G",
        );
        assert!(args.contains(&"--vfs-cache-max-size=15G".to_string()));
        assert!(args.contains(&"--rc-addr=127.0.0.1:5572".to_string()));
        assert!(args.contains(&"--rc-user=podmesh".to_string()));
        assert!(!args.contains(&"--rc-no-auth".to_string()));
    }

    #[test]
    fn test_per_drive_rc_port_isolation() {
        assert_eq!(rc_addr_for_drive("Z:"), "127.0.0.1:5572");
        assert_eq!(rc_addr_for_drive("Y:"), "127.0.0.1:5573");
        assert_eq!(rc_addr_for_drive("X:\\"), "127.0.0.1:5574");
    }

    #[test]
    fn test_base64_encode_rfc4648() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(
            base64_encode(b"podmesh:0123456789abcdef0123456789abcdef"),
            "cG9kbWVzaDowMTIzNDU2Nzg5YWJjZGVmMDEyMzQ1Njc4OWFiY2RlZg=="
        );
    }

    #[test]
    fn test_default_endpoint_is_infrastructure_agnostic() {
        let ep = default_endpoint();
        assert_eq!(ep, "http://127.0.0.1:9000");
        assert!(!ep.contains("198.51.100."));
    }

    #[test]
    fn test_credentials_env_parsing() {
        let sample = "# Comment\nMESHFS_ACCESS_KEY=\"ak-test\"\nMESHFS_SECRET_KEY='sk-test'\n";
        let parsed = parse_credentials_env(sample);
        assert_eq!(parsed, Some(("ak-test".to_string(), "sk-test".to_string())));
    }

    #[test]
    fn test_stranded_cache_receipt_formatting() {
        let receipt = format_stranded_cache_receipt(
            "Z:",
            "timeout on 507 QuotaExceeded",
            "{\"uploadsQueued\": 2}",
            1730000000,
        );
        assert!(receipt.contains("\"schema\": \"podmesh.windows.stranded-cache.v1\""));
        assert!(receipt.contains("\"destructive_cache_wipe_refused\": true"));
    }

    #[test]
    fn test_missing_credentials_fail_closed() {
        let non_existent = vec![PathBuf::from("/tmp/podmesh-win-nonexistent-99999.env")];
        let res = load_credentials_from_sources(None, None, &non_existent, false, false);
        assert!(res.is_err());
        assert!(res.unwrap_err().contains("FAIL-CLOSED"));
    }

    #[test]
    #[cfg(unix)]
    fn test_env_file_permissions_reject_0644_and_accept_0600() {
        let path_bad = PathBuf::from(format!(
            "/tmp/podmesh-win-test-0644-{}.env",
            std::process::id()
        ));
        let path_ok = PathBuf::from(format!(
            "/tmp/podmesh-win-test-0600-{}.env",
            std::process::id()
        ));
        let content = "MESHFS_ACCESS_KEY=ak-win\nMESHFS_SECRET_KEY=sk-win\n";

        fs::write(&path_bad, content).unwrap();
        fs::set_permissions(&path_bad, fs::Permissions::from_mode(0o644)).unwrap();
        let err_res = load_credentials_from_sources(
            None,
            None,
            std::slice::from_ref(&path_bad),
            false,
            false,
        );
        let _ = fs::remove_file(&path_bad);
        assert!(err_res.is_err());
        assert!(err_res.unwrap_err().contains("SECURITY VIOLATION"));

        fs::write(&path_ok, content).unwrap();
        fs::set_permissions(&path_ok, fs::Permissions::from_mode(0o600)).unwrap();
        let ok_res =
            load_credentials_from_sources(None, None, std::slice::from_ref(&path_ok), false, false);
        let _ = fs::remove_file(&path_ok);
        assert_eq!(
            ok_res.unwrap(),
            ("ak-win".to_string(), "sk-win".to_string())
        );
    }

    #[test]
    fn test_strict_allowlist_windows_acl_check_and_lock_scripts() {
        let p = Path::new("C:\\ProgramData\\PodMesh\\windows-mount.env");

        let global_check = build_windows_acl_check_script(p, true);
        assert!(global_check.contains("$ErrorActionPreference = 'Stop'"));
        assert!(global_check.contains("$allowed = @('S-1-5-18','S-1-5-32-544')"));
        assert!(!global_check.contains("WindowsIdentity]::GetCurrent()"));
        assert!(global_check.contains("GetOwner([System.Security.Principal.SecurityIdentifier])"));
        assert!(global_check.contains("$allowed -notcontains $ownerSid"));
        assert!(global_check.contains("$allowed -notcontains $sid"));
        assert!(global_check.contains("exit 11"));
        assert!(global_check.contains("exit 10"));

        let user_check = build_windows_acl_check_script(p, false);
        assert!(user_check.contains("$allowed = @('S-1-5-18','S-1-5-32-544')"));
        assert!(user_check.contains("WindowsIdentity]::GetCurrent().User.Value"));
        assert!(user_check.contains("$allowed += $me"));
        assert!(user_check.contains("GetOwner([System.Security.Principal.SecurityIdentifier])"));

        let global_file_lock = build_windows_lock_file_acl_script(p, false);
        assert!(global_file_lock.contains("New-Object System.Security.AccessControl.FileSecurity"));
        assert!(global_file_lock.contains("$acl.SetAccessRuleProtection($true, $false)"));
        assert!(global_file_lock.contains("RemoveAccessRuleSpecific"));
        assert!(global_file_lock.contains("$acl.SetOwner($adminSid)"));
        assert!(!global_file_lock.contains(
            "AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($me"
        ));
        assert!(global_file_lock.contains("Set-Acl -LiteralPath $p -AclObject $acl"));

        let user_file_lock = build_windows_lock_file_acl_script(p, true);
        assert!(user_file_lock.contains("New-Object System.Security.AccessControl.FileSecurity"));
        assert!(user_file_lock.contains("$acl.SetOwner($me)"));
        assert!(user_file_lock.contains("FileSystemAccessRule($me"));

        let dir = Path::new("C:\\ProgramData\\PodMesh");
        let global_dir_lock = build_windows_lock_directory_acl_script(dir, false);
        assert!(
            global_dir_lock.contains("New-Object System.Security.AccessControl.DirectorySecurity")
        );
        assert!(global_dir_lock.contains("ContainerInherit,ObjectInherit"));
        assert!(global_dir_lock.contains("$acl.SetAccessRuleProtection($true, $false)"));
        assert!(global_dir_lock.contains("RemoveAccessRuleSpecific"));
        assert!(global_dir_lock.contains("$acl.SetOwner($adminSid)"));
    }

    #[test]
    fn test_schtasks_persists_custom_rc_addr_in_userland_and_global() {
        let ul_default = build_schtasks_create_args(
            "logos",
            "C:\\Program Files\\PodMesh\\podmesh-windows-mount.exe",
            "Y:",
            "http://127.0.0.1:9000",
            "meshfs-default",
            "10G",
            None,
            false,
        );
        let ul_tr_default = &ul_default[11];
        assert!(ul_tr_default.contains("daemon Y: http://127.0.0.1:9000 meshfs-default"));
        assert!(!ul_tr_default.contains("--rc-addr="));
        assert!(!ul_tr_default.contains("--global"));

        let ul_custom = build_schtasks_create_args(
            "logos",
            "C:\\Program Files\\PodMesh\\podmesh-windows-mount.exe",
            "Y:",
            "http://127.0.0.1:9000",
            "meshfs-default",
            "10G",
            Some("127.0.0.1:5599"),
            false,
        );
        let ul_tr_custom = &ul_custom[11];
        assert!(ul_tr_custom.contains("--rc-addr=127.0.0.1:5599"));
        assert!(!ul_tr_custom.contains("--global"));

        let gl_custom = build_schtasks_create_args(
            "SYSTEM",
            "C:\\Program Files\\PodMesh\\podmesh-windows-mount.exe",
            "Y:",
            "http://127.0.0.1:9000",
            "meshfs-default",
            "12G",
            Some("127.0.0.1:5600"),
            true,
        );
        assert_eq!(gl_custom[2], "SYSTEM");
        assert_eq!(gl_custom[8], "PodMesh-MeshFS-Drive-Y");
        let gl_tr_custom = &gl_custom[10];
        assert!(gl_tr_custom.contains("supervise Y: http://127.0.0.1:9000 meshfs-default"));
        assert!(gl_tr_custom.contains("--vfs-cache-max-size=12G"));
        assert!(gl_tr_custom.contains("--rc-addr=127.0.0.1:5600"));
        assert!(gl_tr_custom.ends_with(" --global"));
    }

    #[test]
    fn test_userland_rc_token_fallback_never_uses_programdata() {
        let with_local = resolve_rc_token_file_path(
            "Y:",
            false,
            None,
            None,
            Some("C:\\Users\\logos\\AppData\\Local"),
            Some("C:\\Users\\logos"),
            None,
        );
        assert_eq!(
            with_local.to_string_lossy(),
            "C:\\Users\\logos\\AppData\\Local\\PodMesh\\rc-windows-Y.token"
        );

        let fallback_profile = resolve_rc_token_file_path(
            "Y:",
            false,
            None,
            None,
            None,
            Some("C:\\Users\\logos"),
            None,
        );
        assert_eq!(
            fallback_profile.to_string_lossy(),
            "C:\\Users\\logos\\AppData\\Local\\PodMesh\\rc-windows-Y.token"
        );
        assert!(!fallback_profile
            .to_string_lossy()
            .to_ascii_lowercase()
            .contains("programdata"));

        let fallback_no_profile = resolve_rc_token_file_path(
            "Z:",
            false,
            None,
            None,
            Some("   "),
            None,
            Some("C:\\Users\\logos\\Temp"),
        );
        assert_eq!(
            fallback_no_profile.to_string_lossy(),
            "C:\\Users\\logos\\Temp\\PodMesh\\rc-windows.token"
        );
        assert!(!fallback_no_profile
            .to_string_lossy()
            .to_ascii_lowercase()
            .contains("programdata"));

        let global_state_dir = resolve_rc_token_file_path(
            "Y:",
            true,
            None,
            Some("C:\\ProgramData\\PodMesh-test"),
            None,
            None,
            None,
        );
        assert_eq!(
            global_state_dir.to_string_lossy(),
            "C:\\ProgramData\\PodMesh-test\\rc-global-Y.token"
        );
    }

    #[test]
    fn test_http_request_loopback_and_auth_header() {
        assert!(http_request(
            "GET",
            "https://127.0.0.1:9000/healthz",
            None,
            Duration::from_secs(1)
        )
        .unwrap_err()
        .contains("unsupported URL scheme"));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let expected_auth = format!(
            "Authorization: Basic {}",
            base64_encode(b"podmesh:test-rc-token-0123456789")
        );

        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 2048];
            let n = stream.read(&mut req_buf).unwrap();
            let req_text = String::from_utf8_lossy(&req_buf[..n]).to_string();
            let resp = if req_text.contains(&expected_auth) {
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"uploadsQueued\":0}\n"
            } else {
                "HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\nUnauthorized\n"
            };
            stream.write_all(resp.as_bytes()).unwrap();
            let _ = stream.flush();
        });

        let url = format!("http://{}/vfs/stats", addr);
        let (code, body) = http_request(
            "POST",
            &url,
            Some(("podmesh", "test-rc-token-0123456789")),
            Duration::from_secs(2),
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(code, 200);
        assert_eq!(body, "{\"uploadsQueued\":0}");
    }

    #[test]
    fn test_find_self_bin_resolves_current_executable() {
        let resolved = find_self_bin();
        assert!(!resolved.is_empty());
        assert!(Path::new(&resolved).exists());

        let missing = Path::new("/nonexistent/podmesh-windows-mount.exe");
        assert_eq!(
            resolve_self_bin_from_candidates(Some(missing), true),
            "C:\\Program Files\\PodMesh\\podmesh-windows-mount.exe"
        );
        assert_eq!(
            resolve_self_bin_from_candidates(Some(missing), false),
            "podmesh-windows-mount.exe"
        );
    }

    #[test]
    fn test_dpapi_scope_separation_local_machine_vs_current_user() {
        let p = Path::new("C:\\ProgramData\\PodMesh\\secret.dpapi");
        let global_unprotect = build_dpapi_unprotect_script(p, true);
        let user_unprotect = build_dpapi_unprotect_script(p, false);
        assert!(global_unprotect.contains("DataProtectionScope]::LocalMachine"));
        assert!(user_unprotect.contains("DataProtectionScope]::CurrentUser"));

        let global_protect = build_dpapi_protect_script(p, true);
        let user_protect = build_dpapi_protect_script(p, false);
        assert!(global_protect.contains("DataProtectionScope]::LocalMachine"));
        assert!(user_protect.contains("DataProtectionScope]::CurrentUser"));
    }

    #[test]
    fn test_random_rc_token_shares_zero_substring_with_s3_secret() {
        let fake_s3_secret = "WindowsSecretS3KeyMaterial1234567890";
        let token1 = generate_random_rc_token();
        let token2 = generate_random_rc_token();
        assert_eq!(token1.len(), 32);
        assert_ne!(token1, token2);
        assert!(!token1.contains(&fake_s3_secret[..8]));
        assert!(!fake_s3_secret.contains(&token1[..8]));
    }

    #[test]
    fn test_atomic_locked_secret_write_and_closed_loop_verify() {
        let dir = env::temp_dir().join(format!("podmesh-locked-write-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let target = dir.join("rc-windows-Y.token");
        let tmp = staging_tmp_path_for(&target);

        write_locked_secret_bytes(&target, b"0123456789abcdef0123456789abcdef", false).unwrap();
        assert!(target.exists());
        assert!(!tmp.exists());
        let readback = read_secure_env_file(&target, false).unwrap();
        assert_eq!(readback, "0123456789abcdef0123456789abcdef");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_http_truncation_and_vfs_drain_positive_zero_proof() {
        assert!(vfs_stats_confirm_clean_drain("").is_err());
        assert!(vfs_stats_confirm_clean_drain("{}").is_err());
        assert!(vfs_stats_confirm_clean_drain("{\"uploadsInProgress\":0}").is_err());
        assert!(
            vfs_stats_confirm_clean_drain("{\"diskCache\":{\"uploadsInProgress\":0}}").is_err()
        );
        assert!(vfs_stats_confirm_clean_drain(
            r#"{"diskCache":{"erroredFiles":0,"uploadsInProgress":0,"uploadsQueued":0}"#
        )
        .is_err());
        assert!(vfs_stats_confirm_clean_drain(
            r#"{"diskCache":{},"erroredFiles":0,"uploadsInProgress":0,"uploadsQueued":0}"#
        )
        .is_err());

        let dirty_queued =
            r#"{"diskCache":{"erroredFiles":0,"uploadsInProgress":0,"uploadsQueued":1}}"#;
        assert_eq!(vfs_stats_confirm_clean_drain(dirty_queued), Ok(false));

        let clean_stats = r#"{"diskCache":{"bytesUsed":0,"erroredFiles":0,"outOfSpace":false,"uploadsInProgress":0,"uploadsQueued":0}}"#;
        assert_eq!(vfs_stats_confirm_clean_drain(clean_stats), Ok(true));

        let utf8_split_chunked = b"1\r\n\xc3\r\n1\r\n\xa9\r\n0\r\n\r\n";
        let decoded = decode_chunked_body_bytes(utf8_split_chunked).expect("utf8 split chunked");
        assert_eq!(std::str::from_utf8(&decoded).unwrap(), "é");
        let with_trailer_ok = b"2\r\nok\r\n0\r\nX-Test: value\r\n\r\n";
        assert_eq!(decode_chunked_body_bytes(with_trailer_ok).unwrap(), b"ok");
        assert!(decode_chunked_body_bytes(b"5\r\nhello\r\n").is_err());
        assert!(decode_chunked_body_bytes(b"2\r\nok\r\n0\r\nX-Test: value\r\n").is_err());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for idx in 0..2 {
                let (mut s, _) = listener.accept().unwrap();
                let mut req = [0u8; 512];
                let _ = s.read(&mut req);
                let wire: &[u8] = if idx == 0 {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"partial\":"
                } else {
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked"
                };
                let _ = s.write_all(wire);
                let _ = s.flush();
            }
        });

        let url = format!("http://{}/vfs/stats", addr);
        assert!(http_request("POST", &url, None, Duration::from_secs(2))
            .expect_err("truncated Content-Length must fail")
            .contains("truncated HTTP response body"));
        assert!(http_request("POST", &url, None, Duration::from_secs(2))
            .expect_err("missing header terminator must fail")
            .contains("incomplete HTTP response"));
        server.join().unwrap();
    }
}
