//! Single-instance enforcement via a Windows Named Mutex plus a Named Pipe
//! used by a second launch to wake the first instance instead of starting a
//! duplicate process.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::platform::PlatformEvent;

pub const MUTEX_NAME: &str = "Local\\neogent-desktop-single-instance";
pub const WAKE_MESSAGE: &[u8] = b"wake\n";

/// Build the per-user wake pipe name. The user name is sanitized so it can be
/// embedded safely in a pipe path; unicode/non-ASCII names fall back to a
/// simple hash-based suffix to avoid collisions.
pub fn pipe_name_for_user(user: Option<&str>) -> String {
    let raw = user.unwrap_or("").trim();
    if raw.is_empty() {
        return "\\\\.\\pipe\\neogent-desktop-wake-default".to_string();
    }
    let ascii: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let has_non_ascii = !raw.is_ascii();
    if has_non_ascii || ascii.chars().all(|c| c == '_') {
        let mut hash: u64 = 1469598103934665603;
        for byte in raw.as_bytes() {
            hash ^= *byte as u64;
            hash = hash.wrapping_mul(1099511628211);
        }
        format!("\\\\.\\pipe\\neogent-desktop-wake-u{hash:016x}")
    } else {
        format!("\\\\.\\pipe\\neogent-desktop-wake-{ascii}")
    }
}

pub fn current_pipe_name() -> String {
    pipe_name_for_user(std::env::var("USERNAME").ok().as_deref())
}

#[cfg(target_os = "windows")]
mod win32 {
    use super::*;
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, ERROR_PIPE_CONNECTED, GENERIC_WRITE, GetLastError,
        HANDLE, INVALID_HANDLE_VALUE, WIN32_ERROR,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_MODE, OPEN_EXISTING, PIPE_ACCESS_INBOUND,
        ReadFile, WriteFile,
    };
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
        PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
    };
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::core::PCWSTR;

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub enum SingleInstanceMode {
        Primary(SingleInstanceGuard),
        Secondary,
    }

    /// Guard owning the named mutex for the lifetime of the primary instance.
    pub struct SingleInstanceGuard {
        mutex: Option<HANDLE>,
        pipe_name: String,
        stop: Arc<AtomicBool>,
        pipe_handle: Arc<Mutex<Option<isize>>>,
        listener: Option<std::thread::JoinHandle<()>>,
    }

    /// Attempt to become the primary instance. A second launch notifies the
    /// primary through the wake pipe and returns `Secondary`.
    pub fn acquire() -> SingleInstanceMode {
        let mutex_name: Vec<u16> = wide(MUTEX_NAME);
        let pipe_name = current_pipe_name();

        let mut is_secondary = false;
        let mut mutex_handle: Option<HANDLE> = None;
        unsafe {
            // Clear stale last-error before checking ERROR_ALREADY_EXISTS.
            let _ = GetLastError();
            match CreateMutexW(None, false, PCWSTR(mutex_name.as_ptr())) {
                Ok(handle) => {
                    if GetLastError() == ERROR_ALREADY_EXISTS {
                        is_secondary = true;
                        let _ = CloseHandle(handle);
                    } else {
                        mutex_handle = Some(handle);
                    }
                }
                Err(_) => {
                    // Fall back to pipe-only detection: try to notify an
                    // existing primary; if none answers we become primary.
                    if notify_primary(&pipe_name) {
                        is_secondary = true;
                    }
                }
            }
        }

        if is_secondary {
            for _ in 0..12 {
                if notify_primary(&pipe_name) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            return SingleInstanceMode::Secondary;
        }

        SingleInstanceMode::Primary(SingleInstanceGuard {
            mutex: mutex_handle,
            pipe_name,
            stop: Arc::new(AtomicBool::new(false)),
            pipe_handle: Arc::new(Mutex::new(None)),
            listener: None,
        })
    }

    fn notify_primary(pipe_name: &str) -> bool {
        let name: Vec<u16> = wide(pipe_name);
        let pcwstr = PCWSTR(name.as_ptr());
        unsafe {
            let _ = WaitNamedPipeW(pcwstr, 600);
            let result = CreateFileW(
                pcwstr,
                GENERIC_WRITE.0,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            );
            let Ok(handle) = result else {
                return false;
            };
            let mut written = 0u32;
            let ok = WriteFile(handle, Some(WAKE_MESSAGE), Some(&mut written), None).is_ok();
            let _ = CloseHandle(handle);
            ok
        }
    }

    impl SingleInstanceGuard {
        pub fn pipe_name(&self) -> &str {
            &self.pipe_name
        }

        /// Start the named-pipe listener thread. Every wake message becomes a
        /// `PlatformEvent::SecondInstanceWake` on `sender`.
        pub fn start_listener(
            &mut self,
            sender: tokio::sync::mpsc::UnboundedSender<PlatformEvent>,
        ) {
            if self.listener.is_some() {
                return;
            }
            let pipe_name = self.pipe_name.clone();
            let stop = self.stop.clone();
            let pipe_handle = self.pipe_handle.clone();
            let handle = std::thread::Builder::new()
                .name("neogent-single-instance".into())
                .spawn(move || {
                    let name: Vec<u16> = wide(&pipe_name);
                    while !stop.load(Ordering::SeqCst) {
                        let pipe = unsafe {
                            CreateNamedPipeW(
                                PCWSTR(name.as_ptr()),
                                PIPE_ACCESS_INBOUND,
                                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                                PIPE_UNLIMITED_INSTANCES,
                                64,
                                64,
                                0,
                                None,
                            )
                        };
                        if pipe == INVALID_HANDLE_VALUE || pipe.0.is_null() {
                            std::thread::sleep(Duration::from_millis(120));
                            continue;
                        }
                        if let Ok(mut slot) = pipe_handle.lock() {
                            *slot = Some(pipe.0 as isize);
                        }
                        let connected = unsafe {
                            match ConnectNamedPipe(pipe, None) {
                                Ok(()) => true,
                                Err(_) => {
                                    GetLastError() == ERROR_PIPE_CONNECTED
                                        || GetLastError() == WIN32_ERROR(0)
                                }
                            }
                        };
                        if connected && !stop.load(Ordering::SeqCst) {
                            let mut buffer = [0u8; 32];
                            let mut read = 0u32;
                            let read_ok = unsafe {
                                ReadFile(pipe, Some(&mut buffer), Some(&mut read), None).is_ok()
                            };
                            if read_ok && read > 0 {
                                let _ = sender.send(PlatformEvent::SecondInstanceWake);
                            }
                        }
                        unsafe {
                            let _ = DisconnectNamedPipe(pipe);
                            let _ = CloseHandle(pipe);
                        }
                        if let Ok(mut slot) = pipe_handle.lock() {
                            *slot = None;
                        }
                    }
                });
            if let Ok(handle) = handle {
                self.listener = Some(handle);
            }
        }

        pub fn stop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            // Unblock a pending ConnectNamedPipe call by connecting to our own pipe.
            let _ = notify_primary(&self.pipe_name);
            if let Some(handle) = self.listener.take() {
                let _ = handle.join();
            }
        }
    }

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            self.stop();
            if let Some(mutex) = self.mutex.take() {
                unsafe {
                    let _ = CloseHandle(mutex);
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub use win32::{SingleInstanceGuard, SingleInstanceMode, acquire};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipe_name_is_per_user_and_sanitized() {
        assert_eq!(
            pipe_name_for_user(Some("Alice")),
            "\\\\.\\pipe\\neogent-desktop-wake-alice"
        );
        assert_eq!(
            pipe_name_for_user(Some("john.doe-1")),
            "\\\\.\\pipe\\neogent-desktop-wake-john_doe-1"
        );
        assert_eq!(
            pipe_name_for_user(None),
            "\\\\.\\pipe\\neogent-desktop-wake-default"
        );
        let unicode = pipe_name_for_user(Some("张三"));
        assert!(unicode.starts_with("\\\\.\\pipe\\neogent-desktop-wake-u"));
        assert_ne!(unicode, pipe_name_for_user(Some("李四")));
        assert!(MUTEX_NAME.contains("neogent"));
        assert_eq!(WAKE_MESSAGE, b"wake\n");
    }
}
