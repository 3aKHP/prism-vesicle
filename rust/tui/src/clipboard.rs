//! Terminal OSC-52 and native platform command clipboard integration.
//!
//! Uses system clipboard utilities (`wl-copy`/`xclip`, `pbcopy`/`osascript`,
//! PowerShell on Windows/WSL) with bounded timeouts, bounded image byte reads
//! matching `vesicle-attachments`, and clean child reaping.

use std::io::{IsTerminal, Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use unicode_segmentation::UnicodeSegmentation;

/// Default wall-clock budget for any platform clipboard subprocess.
pub const DEFAULT_CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum raw UTF-8 payload encoded into an OSC-52 terminal sequence
/// (produces <= 100_000 base64 bytes, staying within common terminal limits).
pub const MAX_OSC52_TEXT_BYTES: usize = 75_000;

/// Maximum clipboard image size accepted, matching `vesicle-attachments` (20 MiB).
pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = vesicle_attachments::MAX_FILE_BYTES as usize;

/// Maximum base64 stdout size accepted from Windows PowerShell image capture
/// (ceil(20 MiB * 4 / 3) plus margin for line endings).
const MAX_WINDOWS_BASE64_BYTES: usize = (MAX_CLIPBOARD_IMAGE_BYTES / 3 + 2) * 4 + 4096;

const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Platform clipboard command specification (pure data, testable on all OSes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardCommand {
    pub program: String,
    pub args: Vec<String>,
    pub stdin: Option<Vec<u8>>,
}

/// Abstract clipboard transport for deterministic testing without spawning host tools.
pub trait ClipboardBackend {
    fn write_osc52(&self, sequence: &str) -> bool;
    fn copy_platform_text(&self, text: &str) -> bool;
    fn read_platform_image(&self) -> Option<Vec<u8>>;
}

/// Build an OSC-52 clipboard write sequence (`ESC ] 52 ; c ; <base64> BEL`),
/// bounded to `MAX_OSC52_TEXT_BYTES` on a grapheme boundary.
pub fn osc52_sequence(text: &str) -> String {
    let bounded = truncate_utf8_graphemes(text, MAX_OSC52_TEXT_BYTES);
    let encoded = STANDARD.encode(bounded.as_bytes());
    format!("\x1b]52;c;{encoded}\x07")
}

/// Build the Windows PowerShell clipboard copy command.
/// Transports arbitrary Unicode safely via UTF-8 base64 over stdin and a
/// UTF-16LE `-EncodedCommand` script so codepage issues cannot corrupt text.
pub fn windows_copy_command(text: &str) -> ClipboardCommand {
    let script = [
        "$base64 = [Console]::In.ReadToEnd()",
        "$text = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($base64))",
        "Set-Clipboard -Value $text",
    ]
    .join("\n");
    ClipboardCommand {
        program: "powershell.exe".to_owned(),
        args: vec![
            "-NoProfile".to_owned(),
            "-NonInteractive".to_owned(),
            "-EncodedCommand".to_owned(),
            encode_utf16_le_base64(&script),
        ],
        stdin: Some(STANDARD.encode(text.as_bytes()).into_bytes()),
    }
}

/// Candidate PowerShell executable paths for Windows/WSL clipboard image capture.
pub const fn windows_image_command_names(wsl: bool) -> &'static [&'static str] {
    if wsl {
        &[
            "/mnt/c/Program Files/PowerShell/7/pwsh.exe",
            "pwsh.exe",
            "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe",
            "powershell.exe",
        ]
    } else {
        &["pwsh.exe", "powershell.exe", "pwsh", "powershell"]
    }
}

/// Build the ordered Windows/WSL PowerShell clipboard image capture commands.
pub fn windows_image_commands(wsl: bool) -> Vec<ClipboardCommand> {
    let script = [
        "$img = Get-Clipboard -Format Image",
        "if ($null -eq $img) { exit 2 }",
        "$stream = [System.IO.MemoryStream]::new()",
        "$img.Save($stream, [System.Drawing.Imaging.ImageFormat]::Png)",
        "[Console]::Out.Write([Convert]::ToBase64String($stream.ToArray()))",
    ]
    .join("\n");
    let encoded = encode_utf16_le_base64(&script);
    windows_image_command_names(wsl)
        .iter()
        .map(|program| ClipboardCommand {
            program: (*program).to_owned(),
            args: vec![
                "-NoProfile".to_owned(),
                "-NonInteractive".to_owned(),
                "-EncodedCommand".to_owned(),
                encoded.clone(),
            ],
            stdin: None,
        })
        .collect()
}

/// Pure WSL detection helper testable on any platform.
pub fn detect_wsl(
    is_linux: bool,
    wsl_distro: Option<&str>,
    wsl_interop: Option<&str>,
    proc_version: Option<&str>,
) -> bool {
    if !is_linux {
        return false;
    }
    if wsl_distro.is_some_and(|v| !v.is_empty()) || wsl_interop.is_some_and(|v| !v.is_empty()) {
        return true;
    }
    proc_version.is_some_and(|version| {
        let lower = version.to_ascii_lowercase();
        lower.contains("microsoft") || lower.contains("wsl")
    })
}

/// Detect whether the current process is running inside Windows Subsystem for Linux.
pub fn is_wsl() -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    let distro = std::env::var("WSL_DISTRO_NAME").ok();
    let interop = std::env::var("WSL_INTEROP").ok();
    let proc_version = std::fs::read_to_string("/proc/version").ok();
    detect_wsl(
        true,
        distro.as_deref(),
        interop.as_deref(),
        proc_version.as_deref(),
    )
}

/// Validate clipboard image bytes against `vesicle-attachments` size and magic-byte rules.
pub fn validate_clipboard_image(bytes: &[u8]) -> Option<&'static str> {
    if bytes.is_empty() || bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return None;
    }
    vesicle_attachments::detect_media_type(bytes)
}

/// Copy text using both terminal OSC-52 and the platform clipboard backend.
pub fn copy_text_with_backend(backend: &dyn ClipboardBackend, text: &str) -> bool {
    let osc52_ok = backend.write_osc52(&osc52_sequence(text));
    let platform_ok = backend.copy_platform_text(text);
    osc52_ok || platform_ok
}

/// Read and validate an image (PNG/JPEG/GIF/WebP, <= 20 MiB) from the backend.
pub fn read_image_with_backend(backend: &dyn ClipboardBackend) -> Option<Vec<u8>> {
    let bytes = backend.read_platform_image()?;
    validate_clipboard_image(&bytes)?;
    Some(bytes)
}

/// Copy text to the host clipboard via OSC-52 and native platform command fallback.
pub fn copy_text_to_clipboard(text: &str) -> bool {
    copy_text_with_backend(&SystemClipboard::default(), text)
}

/// Read an image from the host clipboard, validated for magic bytes and max size.
pub fn read_image_from_clipboard() -> Option<Vec<u8>> {
    read_image_with_backend(&SystemClipboard::default())
}

/// Native platform command clipboard backend with bounded timeouts.
#[derive(Clone, Copy, Debug)]
pub struct SystemClipboard {
    pub timeout: Duration,
}

impl Default for SystemClipboard {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_CLIPBOARD_TIMEOUT,
        }
    }
}

impl ClipboardBackend for SystemClipboard {
    fn write_osc52(&self, sequence: &str) -> bool {
        let mut stdout = std::io::stdout();
        if !stdout.is_terminal() {
            return false;
        }
        stdout.write_all(sequence.as_bytes()).is_ok() && stdout.flush().is_ok()
    }

    fn copy_platform_text(&self, text: &str) -> bool {
        if cfg!(target_os = "windows") {
            let cmd = windows_copy_command(text);
            return run_write_command(&cmd, self.timeout);
        }
        if cfg!(target_os = "macos") {
            let cmd = ClipboardCommand {
                program: "pbcopy".to_owned(),
                args: Vec::new(),
                stdin: Some(text.as_bytes().to_vec()),
            };
            return run_write_command(&cmd, self.timeout);
        }
        let wl_copy = ClipboardCommand {
            program: "wl-copy".to_owned(),
            args: Vec::new(),
            stdin: Some(text.as_bytes().to_vec()),
        };
        if run_write_command(&wl_copy, self.timeout) {
            return true;
        }
        let xclip = ClipboardCommand {
            program: "xclip".to_owned(),
            args: vec!["-selection".to_owned(), "clipboard".to_owned()],
            stdin: Some(text.as_bytes().to_vec()),
        };
        run_write_command(&xclip, self.timeout)
    }

    fn read_platform_image(&self) -> Option<Vec<u8>> {
        if (cfg!(target_os = "windows") || is_wsl())
            && let Some(bytes) = read_windows_clipboard_image(self.timeout)
        {
            return Some(bytes);
        }
        if cfg!(target_os = "macos") {
            return read_macos_clipboard_image(self.timeout);
        }
        if cfg!(target_os = "linux") {
            return read_linux_clipboard_image(self.timeout);
        }
        None
    }
}

fn read_windows_clipboard_image(timeout: Duration) -> Option<Vec<u8>> {
    for cmd in windows_image_commands(is_wsl()) {
        let Some(raw) = run_capture_command(&cmd, timeout, MAX_WINDOWS_BASE64_BYTES) else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&raw) else {
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(decoded) = STANDARD.decode(trimmed) else {
            continue;
        };
        if validate_clipboard_image(&decoded).is_some() {
            return Some(decoded);
        }
    }
    None
}

fn read_macos_clipboard_image(timeout: Duration) -> Option<Vec<u8>> {
    let dir = tempfile::Builder::new()
        .prefix("vesicle-clipboard-")
        .tempdir()
        .ok()?;
    let path = dir.path().join("clipboard.png");
    let path_str = path.to_str()?;
    let escaped_path = path_str.replace('\\', "\\\\").replace('"', "\\\"");
    let scripts = [
        "set png_data to (the clipboard as «class PNGf»)".to_owned(),
        format!("set fp to open for access POSIX file \"{escaped_path}\" with write permission"),
        "write png_data to fp".to_owned(),
        "close access fp".to_owned(),
    ];
    let mut args = Vec::with_capacity(scripts.len() * 2);
    for script in scripts {
        args.push("-e".to_owned());
        args.push(script);
    }
    let cmd = ClipboardCommand {
        program: "osascript".to_owned(),
        args,
        stdin: None,
    };
    run_capture_command(&cmd, timeout, 4096)?;
    let file = std::fs::File::open(&path).ok()?;
    let mut limited = file.take((MAX_CLIPBOARD_IMAGE_BYTES + 1) as u64);
    let mut bytes = Vec::new();
    limited.read_to_end(&mut bytes).ok()?;
    validate_clipboard_image(&bytes)?;
    Some(bytes)
}

fn read_linux_clipboard_image(timeout: Duration) -> Option<Vec<u8>> {
    let image_types = ["image/png", "image/jpeg", "image/gif", "image/webp"];
    for mime in image_types {
        let wl_paste = ClipboardCommand {
            program: "wl-paste".to_owned(),
            args: vec![
                "--no-newline".to_owned(),
                "--type".to_owned(),
                mime.to_owned(),
            ],
            stdin: None,
        };
        match run_capture_command_outcome(&wl_paste, timeout, MAX_CLIPBOARD_IMAGE_BYTES) {
            CaptureOutcome::Ok(bytes) if validate_clipboard_image(&bytes).is_some() => {
                return Some(bytes);
            }
            CaptureOutcome::NotFound | CaptureOutcome::TimedOut => break,
            CaptureOutcome::Ok(_) | CaptureOutcome::Failed => {}
        }
    }
    for mime in image_types {
        let xclip = ClipboardCommand {
            program: "xclip".to_owned(),
            args: vec![
                "-selection".to_owned(),
                "clipboard".to_owned(),
                "-t".to_owned(),
                mime.to_owned(),
                "-o".to_owned(),
            ],
            stdin: None,
        };
        match run_capture_command_outcome(&xclip, timeout, MAX_CLIPBOARD_IMAGE_BYTES) {
            CaptureOutcome::Ok(bytes) if validate_clipboard_image(&bytes).is_some() => {
                return Some(bytes);
            }
            CaptureOutcome::NotFound | CaptureOutcome::TimedOut => break,
            CaptureOutcome::Ok(_) | CaptureOutcome::Failed => {}
        }
    }
    None
}

enum CaptureOutcome {
    Ok(Vec<u8>),
    NotFound,
    TimedOut,
    Failed,
}

enum WaitOutcome {
    ExitedSuccess,
    ExitedFailure,
    TimedOut,
}

fn configure_command(cmd: &ClipboardCommand) -> Command {
    let mut process = Command::new(&cmd.program);
    process.args(&cmd.args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        process.creation_flags(CREATE_NO_WINDOW);
    }
    process
}

fn run_write_command(cmd: &ClipboardCommand, timeout: Duration) -> bool {
    let mut process = configure_command(cmd);
    process
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let Ok(mut child) = process.spawn() else {
        return false;
    };

    let writer = if let (Some(mut stdin), Some(payload)) = (child.stdin.take(), cmd.stdin.clone()) {
        Some(std::thread::spawn(move || {
            let _ = stdin.write_all(&payload);
            let _ = stdin.flush();
        }))
    } else {
        drop(child.stdin.take());
        None
    };

    let outcome = wait_with_timeout(&mut child, timeout);
    if matches!(outcome, WaitOutcome::ExitedSuccess) {
        if let Some(handle) = writer {
            let _ = handle.join();
        }
        true
    } else {
        false
    }
}

fn run_capture_command(
    cmd: &ClipboardCommand,
    timeout: Duration,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    match run_capture_command_outcome(cmd, timeout, max_bytes) {
        CaptureOutcome::Ok(bytes) => Some(bytes),
        CaptureOutcome::NotFound | CaptureOutcome::TimedOut | CaptureOutcome::Failed => None,
    }
}

fn run_capture_command_outcome(
    cmd: &ClipboardCommand,
    timeout: Duration,
    max_bytes: usize,
) -> CaptureOutcome {
    let mut process = configure_command(cmd);
    process
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = match process.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return CaptureOutcome::NotFound,
        Err(_) => return CaptureOutcome::Failed,
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return CaptureOutcome::Failed;
    };

    let reader = std::thread::spawn(move || -> Option<Vec<u8>> {
        let mut buf = Vec::new();
        let limit = (max_bytes as u64).saturating_add(1);
        stdout.take(limit).read_to_end(&mut buf).ok()?;
        if buf.len() > max_bytes {
            return None;
        }
        Some(buf)
    });

    match wait_with_timeout(&mut child, timeout) {
        WaitOutcome::ExitedSuccess => match reader.join().ok().flatten() {
            Some(bytes) => CaptureOutcome::Ok(bytes),
            None => CaptureOutcome::Failed,
        },
        WaitOutcome::TimedOut => CaptureOutcome::TimedOut,
        WaitOutcome::ExitedFailure => CaptureOutcome::Failed,
    }
}

fn wait_with_timeout(child: &mut std::process::Child, timeout: Duration) -> WaitOutcome {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return if status.success() {
                    WaitOutcome::ExitedSuccess
                } else {
                    WaitOutcome::ExitedFailure
                };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return WaitOutcome::TimedOut;
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return WaitOutcome::ExitedFailure;
            }
        }
    }
}

fn encode_utf16_le_base64(script: &str) -> String {
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    STANDARD.encode(&bytes)
}

fn truncate_utf8_graphemes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = 0;
    for (idx, grapheme) in text.grapheme_indices(true) {
        let next = idx + grapheme.len();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct MockClipboard {
        osc52_ok: bool,
        platform_ok: bool,
        osc52_seen: RefCell<Vec<String>>,
        platform_seen: RefCell<Vec<String>>,
        image_bytes: Option<Vec<u8>>,
    }

    impl ClipboardBackend for MockClipboard {
        fn write_osc52(&self, sequence: &str) -> bool {
            self.osc52_seen.borrow_mut().push(sequence.to_owned());
            self.osc52_ok
        }

        fn copy_platform_text(&self, text: &str) -> bool {
            self.platform_seen.borrow_mut().push(text.to_owned());
            self.platform_ok
        }

        fn read_platform_image(&self) -> Option<Vec<u8>> {
            self.image_bytes.clone()
        }
    }

    #[test]
    fn osc52_sequence_encodes_utf8_and_enforces_grapheme_safe_size_bound() {
        let seq = osc52_sequence("hello 中文");
        assert!(seq.starts_with("\x1b]52;c;"));
        assert!(seq.ends_with('\x07'));
        let payload = &seq["\x1b]52;c;".len()..seq.len() - 1];
        let decoded = STANDARD.decode(payload).unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap(), "hello 中文");

        let oversized = "中".repeat(30_000); // 90_000 bytes > MAX_OSC52_TEXT_BYTES
        let bounded_seq = osc52_sequence(&oversized);
        let bounded_payload = &bounded_seq["\x1b]52;c;".len()..bounded_seq.len() - 1];
        let bounded_decoded = String::from_utf8(STANDARD.decode(bounded_payload).unwrap()).unwrap();
        assert!(bounded_decoded.len() <= MAX_OSC52_TEXT_BYTES);
        assert!(bounded_decoded.chars().all(|c| c == '中'));
    }

    #[test]
    fn windows_copy_command_transports_unicode_via_utf8_base64_and_utf16le_script() {
        let text = "中文复制\n洛天依";
        let cmd = windows_copy_command(text);
        assert_eq!(cmd.program, "powershell.exe");
        assert!(cmd.args.contains(&"-EncodedCommand".to_owned()));
        let stdin = String::from_utf8(cmd.stdin.unwrap()).unwrap();
        assert_eq!(stdin, STANDARD.encode(text.as_bytes()));
        assert!(!stdin.contains("中文"));

        let encoded_script = cmd.args.last().unwrap();
        let raw_utf16 = STANDARD.decode(encoded_script).unwrap();
        let units: Vec<u16> = raw_utf16
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let script = String::from_utf16(&units).unwrap();
        assert!(script.contains("[Text.Encoding]::UTF8.GetString"));
        assert!(script.contains("Set-Clipboard -Value $text"));
    }

    #[test]
    fn windows_image_commands_prefer_pwsh7_on_wsl_and_standard_shells_on_native_windows() {
        let wsl_cmds = windows_image_commands(true);
        let wsl_programs: Vec<&str> = wsl_cmds.iter().map(|c| c.program.as_str()).collect();
        assert_eq!(
            wsl_programs,
            vec![
                "/mnt/c/Program Files/PowerShell/7/pwsh.exe",
                "pwsh.exe",
                "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe",
                "powershell.exe",
            ]
        );

        let win_cmds = windows_image_commands(false);
        let win_programs: Vec<&str> = win_cmds.iter().map(|c| c.program.as_str()).collect();
        assert_eq!(
            win_programs,
            vec!["pwsh.exe", "powershell.exe", "pwsh", "powershell"]
        );
    }

    #[test]
    fn detect_wsl_matches_linux_env_and_proc_version_only() {
        assert!(!detect_wsl(false, Some("Ubuntu"), None, Some("microsoft")));
        assert!(detect_wsl(true, Some("Ubuntu"), None, None));
        assert!(detect_wsl(true, None, Some("/run/WSL/1"), None));
        assert!(detect_wsl(
            true,
            None,
            None,
            Some("Linux version 5.15.146.1-microsoft-standard-WSL2")
        ));
        assert!(!detect_wsl(true, None, None, Some("Linux version 6.8.0")));
    }

    #[test]
    fn read_image_with_backend_validates_magic_bytes_and_max_size() {
        let valid_png = b"\x89PNG\r\n\x1a\nfake-body".to_vec();
        let backend_ok = MockClipboard {
            osc52_ok: true,
            platform_ok: false,
            osc52_seen: RefCell::new(Vec::new()),
            platform_seen: RefCell::new(Vec::new()),
            image_bytes: Some(valid_png.clone()),
        };
        assert_eq!(read_image_with_backend(&backend_ok), Some(valid_png));
        assert!(copy_text_with_backend(&backend_ok, "clip"));
        assert_eq!(backend_ok.platform_seen.borrow().as_slice(), ["clip"]);

        let invalid_magic = MockClipboard {
            osc52_ok: false,
            platform_ok: false,
            osc52_seen: RefCell::new(Vec::new()),
            platform_seen: RefCell::new(Vec::new()),
            image_bytes: Some(b"not-an-image".to_vec()),
        };
        assert_eq!(read_image_with_backend(&invalid_magic), None);

        let mut oversized = b"\x89PNG\r\n\x1a\n".to_vec();
        oversized.resize(MAX_CLIPBOARD_IMAGE_BYTES + 1, 0);
        assert_eq!(validate_clipboard_image(&oversized), None);
    }

    #[cfg(unix)]
    #[test]
    fn capture_command_kills_on_timeout_rejects_max_bytes_and_classifies_not_found() {
        let missing = ClipboardCommand {
            program: "vesicle-nonexistent-clipboard-tool-xyz".to_owned(),
            args: Vec::new(),
            stdin: None,
        };
        assert!(matches!(
            run_capture_command_outcome(&missing, Duration::from_millis(100), 64),
            CaptureOutcome::NotFound
        ));

        let slow = ClipboardCommand {
            program: "sh".to_owned(),
            args: vec!["-c".to_owned(), "sleep 5".to_owned()],
            stdin: None,
        };
        let started = Instant::now();
        let outcome = run_capture_command_outcome(&slow, Duration::from_millis(80), 64);
        assert!(matches!(outcome, CaptureOutcome::TimedOut));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timed out subprocess must be killed promptly without hanging"
        );

        let too_large = ClipboardCommand {
            program: "sh".to_owned(),
            args: vec!["-c".to_owned(), "printf '0123456789abcdef'".to_owned()],
            stdin: None,
        };
        assert!(matches!(
            run_capture_command_outcome(&too_large, Duration::from_secs(1), 8),
            CaptureOutcome::Failed
        ));
        assert!(matches!(
            run_capture_command_outcome(&too_large, Duration::from_secs(1), 16),
            CaptureOutcome::Ok(ref bytes) if bytes == b"0123456789abcdef"
        ));
    }
}
