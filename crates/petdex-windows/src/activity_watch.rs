//! Listen for native Windows directory changes without polling the filesystem.

use petdex_core::{AgentEvent, AttentionCoordinator};
use std::ffi::{c_void, OsString};
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) trait ActivitySource: Send + 'static {
    fn matches(&self, path: &Path) -> bool;
    fn initial_files(&self, _root: &Path) -> Vec<PathBuf> {
        Vec::new()
    }
    fn on_change(&mut self, path: &Path, initial: bool) -> Vec<AgentEvent>;
}

type Handle = *mut c_void;

#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    event: Handle,
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateEventW(
        attributes: Handle,
        manual_reset: i32,
        initial: i32,
        name: *const u16,
    ) -> Handle;
    fn ResetEvent(event: Handle) -> i32;
    fn SetEvent(event: Handle) -> i32;
    fn CreateFileW(
        path: *const u16,
        access: u32,
        share: u32,
        attributes: Handle,
        disposition: u32,
        flags: u32,
        template: Handle,
    ) -> Handle;
    fn ReadDirectoryChangesW(
        directory: Handle,
        buffer: Handle,
        len: u32,
        tree: i32,
        filter: u32,
        bytes: *mut u32,
        overlapped: *mut Overlapped,
        callback: Handle,
    ) -> i32;
    fn WaitForMultipleObjects(count: u32, handles: *const Handle, all: i32, timeout: u32) -> u32;
    fn GetOverlappedResult(
        directory: Handle,
        io: *mut Overlapped,
        bytes: *mut u32,
        wait: i32,
    ) -> i32;
    fn CancelIoEx(directory: Handle, io: *mut Overlapped) -> i32;
}

fn event() -> Option<OwnedHandle> {
    let handle = unsafe { CreateEventW(null_mut(), 1, 0, null()) };
    (!handle.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(handle) })
}

pub(crate) struct Monitor {
    stop: OwnedHandle,
    worker: Option<JoinHandle<()>>,
}

impl Drop for Monitor {
    fn drop(&mut self) {
        unsafe { SetEvent(self.stop.as_raw_handle()) };
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct WatchStatus(Option<&'static AtomicBool>);

impl Drop for WatchStatus {
    fn drop(&mut self) {
        if let Some(online) = self.0 {
            online.store(false, Ordering::Relaxed);
        }
    }
}

pub(crate) fn watch(
    root: PathBuf,
    name: &str,
    source: impl ActivitySource,
    coordinator: Arc<Mutex<AttentionCoordinator>>,
    online: Option<&'static AtomicBool>,
) -> Option<Monitor> {
    let root_z: Vec<u16> = root.as_os_str().encode_wide().chain(Some(0)).collect();
    // FILE_LIST_DIRECTORY, share read/write/delete, OPEN_EXISTING, directory and overlapped I/O.
    let directory = unsafe {
        CreateFileW(
            root_z.as_ptr(),
            1,
            7,
            null_mut(),
            3,
            0x4200_0000,
            null_mut(),
        )
    };
    if directory as isize == -1 {
        return None;
    }
    let directory = unsafe { OwnedHandle::from_raw_handle(directory) };
    let stop = event()?;
    let worker_stop = stop.try_clone().ok()?;
    let worker = thread::Builder::new()
        .name(name.into())
        .spawn(move || run_monitor(root, directory, worker_stop, coordinator, source, online))
        .ok()?;
    Some(Monitor {
        stop,
        worker: Some(worker),
    })
}

fn run_monitor(
    root: PathBuf,
    directory: OwnedHandle,
    stop: OwnedHandle,
    coordinator: Arc<Mutex<AttentionCoordinator>>,
    mut source: impl ActivitySource,
    online: Option<&'static AtomicBool>,
) {
    let Some(changed) = event() else {
        return;
    };
    let mut aligned = vec![0u32; 15 * 1024];
    let capacity = (aligned.len() * size_of::<u32>()) as u32;
    let mut initial = true;
    let dir = directory.as_raw_handle();
    let signals = [stop.as_raw_handle(), changed.as_raw_handle()];
    let mut paths = Vec::new();
    let _status = WatchStatus(online);

    loop {
        let mut request = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            event: signals[1],
        };
        unsafe { ResetEvent(signals[1]) };
        // Names, directories, file size and last-write changes for the whole sessions tree.
        let result = unsafe {
            ReadDirectoryChangesW(
                dir,
                aligned.as_mut_ptr().cast(),
                capacity,
                1,
                0x1b,
                null_mut(),
                &mut request,
                null_mut(),
            )
        };
        if result == 0 && io::Error::last_os_error().raw_os_error() != Some(997) {
            return;
        }

        if initial {
            if let Some(online) = online {
                online.store(true, Ordering::Relaxed);
            }
            paths = source.initial_files(&root);
        }

        for path in paths.drain(..) {
            for update in source.on_change(&path, initial) {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis();
                coordinator
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .ingest(update, now as u64);
            }
        }
        initial = false;

        let mut received = 0;
        if unsafe { WaitForMultipleObjects(2, signals.as_ptr(), 0, u32::MAX) } != 1 {
            // Keep the overlapped request and buffer alive until cancellation has completed.
            unsafe {
                CancelIoEx(dir, &mut request);
                GetOverlappedResult(dir, &mut request, &mut received, 1);
            }
            return;
        }
        if unsafe { GetOverlappedResult(dir, &mut request, &mut received, 0) } == 0 {
            if io::Error::last_os_error().raw_os_error() == Some(1022) {
                paths = source.initial_files(&root);
                continue;
            }
            return;
        }
        if received == 0 {
            paths = source.initial_files(&root);
            continue;
        }
        let bytes =
            unsafe { std::slice::from_raw_parts(aligned.as_ptr().cast::<u8>(), received as usize) };
        paths = notification_paths(&root, bytes, &source);
    }
}

fn notification_paths(root: &Path, mut data: &[u8], source: &impl ActivitySource) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    while let Some(header) = data.get(..12) {
        let read = |offset| u32::from_le_bytes(header[offset..offset + 4].try_into().unwrap());
        let next = read(0) as usize;
        let action = read(4);
        let len = read(8) as usize;
        if let Some(raw_path) = data.get(12..12 + len).filter(|name| name.len() % 2 == 0) {
            if (1..=5).contains(&action) {
                let name: Vec<u16> = raw_path
                    .chunks_exact(2)
                    .map(|b| u16::from_le_bytes([b[0], b[1]]))
                    .collect();
                let path = root.join(OsString::from_wide(&name));
                if source.matches(&path) && !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }
        if next < 12 || next >= data.len() {
            break;
        }
        data = &data[next..];
    }
    paths
}
