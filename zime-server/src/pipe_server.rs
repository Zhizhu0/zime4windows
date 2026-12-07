use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::thread;
use std::time::Instant;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, LocalFree, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, INVALID_HANDLE_VALUE};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    FlushFileBuffers, ReadFile, WriteFile, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};

use crate::protocol::{ClientRequest, ServerResponse, PIPE_NAME};
use crate::session::SharedEngine;
use zime_runtime::logger::log_line;

fn wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

/// Start the AppContainer-accessible Named Pipe server on a background thread.
/// SDDL grants Everyone (WD), ALL APPLICATION PACKAGES (AC), and RESTRICTED APP PACKAGES (S-1-15-2-2)
/// read/write access so Win11 Notepad, Edge, Chrome, UWP, and Win32 apps can all talk to zime-server!
pub fn start_pipe_server(engine: SharedEngine) {
    thread::spawn(move || {
        let pipe_w = wide_null(PIPE_NAME);
        // Allow Everyone + AppContainer + Restricted AppContainer
        let sddl_w = wide_null("D:(A;;GRGW;;;WD)(A;;GRGW;;;AC)(A;;GRGW;;;S-1-15-2-2)");

        loop {
            let mut sd = PSECURITY_DESCRIPTOR::default();
            let has_sd = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(sddl_w.as_ptr()),
                    SDDL_REVISION_1,
                    &mut sd,
                    None,
                )
                .is_ok()
            };

            let mut sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: if has_sd { sd.0 } else { ptr::null_mut() },
                bInheritHandle: false.into(),
            };

            let pipe = unsafe {
                CreateNamedPipeW(
                    PCWSTR(pipe_w.as_ptr()),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    PIPE_UNLIMITED_INSTANCES,
                    16384,
                    16384,
                    0,
                    if has_sd { Some(&mut sa as *mut SECURITY_ATTRIBUTES as *const SECURITY_ATTRIBUTES) } else { None },
                )
            };

            if has_sd && !sd.0.is_null() {
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(sd.0)));
                }
            }

            if pipe == INVALID_HANDLE_VALUE {
                thread::sleep(std::time::Duration::from_millis(200));
                continue;
            }

            let connected = unsafe {
                match ConnectNamedPipe(pipe, None) {
                    Ok(()) => true,
                    Err(_) => GetLastError() == ERROR_PIPE_CONNECTED,
                }
            };

            if !connected {
                unsafe {
                    let _ = CloseHandle(pipe);
                }
                continue;
            }

            let eng_clone = engine.clone();
            let raw_handle = pipe.0 as usize;
            thread::spawn(move || {
                let h = HANDLE(raw_handle as *mut core::ffi::c_void);
                handle_client_pipe(h, eng_clone);
                unsafe {
                    let _ = FlushFileBuffers(h);
                    let _ = DisconnectNamedPipe(h);
                    let _ = CloseHandle(h);
                }
            });
        }
    });
}

fn handle_client_pipe(pipe: HANDLE, engine: SharedEngine) {
    let mut read_buf = [0u8; 4096];
    let mut acc = Vec::<u8>::with_capacity(4096);

    loop {
        let mut bytes_read: u32 = 0;
        let ok = unsafe { ReadFile(pipe, Some(&mut read_buf), Some(&mut bytes_read), None).is_ok() };
        if !ok || bytes_read == 0 {
            break;
        }
        acc.extend_from_slice(&read_buf[..bytes_read as usize]);

        while let Some(nl_pos) = acc.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = acc.drain(..=nl_pos).collect();
            let line = String::from_utf8_lossy(&line_bytes);
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let started = Instant::now();
            let resp = match serde_json::from_str::<ClientRequest>(trimmed) {
                Ok(req) => {
                    if let Ok(mut mgr) = engine.lock() {
                        mgr.handle_request(req)
                    } else {
                        ServerResponse::passthrough_unhandled(false)
                    }
                }
                Err(_) => ServerResponse::passthrough_unhandled(false),
            };
            let elapsed_ms = started.elapsed().as_millis();
            if elapsed_ms >= 150 {
                let preview: String = trimmed.chars().take(80).collect();
                log_line(
                    "PIPE",
                    &format!("slow_req elapsed={}ms req={}", elapsed_ms, preview),
                );
            }

            let mut out = serde_json::to_string(&resp).unwrap_or_else(|_| {
                "{\"eaten\":false,\"preedit\":\"\",\"commit\":null,\"composing\":false,\"passthrough\":false}".to_string()
            });
            out.push('\n');

            let mut written: u32 = 0;
            let write_ok = unsafe {
                WriteFile(pipe, Some(out.as_bytes()), Some(&mut written), None).is_ok()
            };
            if !write_ok {
                return;
            }
        }
    }
}
