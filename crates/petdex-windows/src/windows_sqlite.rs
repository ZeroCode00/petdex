//! Read-only access through the system copy of SQLite on Windows.

use std::ffi::{c_char, c_int, c_void, CString};
use std::path::Path;

const SQLITE_OPEN_READONLY: c_int = 1;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SqliteError {
    Unavailable,
    OpenFailed,
    ReadFailed,
}

#[repr(C)]
struct DatabaseHandle {
    _opaque: [u8; 0],
}

#[repr(C)]
struct StatementHandle {
    _opaque: [u8; 0],
}

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryExW(path: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    fn FreeLibrary(module: *mut c_void) -> c_int;
}
struct SystemLibrary(*mut c_void);

impl Drop for SystemLibrary {
    fn drop(&mut self) {
        // SAFETY: this handle was returned by LoadLibraryExW and is owned here.
        unsafe { FreeLibrary(self.0) };
    }
}

macro_rules! sqlite_api {
    ($($function:ident: $signature:ty),+ $(,)?) => {
        pub(crate) struct Sqlite {
            _library: SystemLibrary,
            $($function: $signature),+
        }

        impl Sqlite {
            pub(crate) fn load() -> Result<Self, SqliteError> {
                let name: Vec<_> = "winsqlite3.dll".encode_utf16().chain([0]).collect();
                // SAFETY: name is NUL-terminated. Search only the Windows system directory.
                let handle = unsafe {
                    LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32)
                };
                if handle.is_null() {
                    return Err(SqliteError::Unavailable);
                }
                let library = SystemLibrary(handle);
                Ok(Self {
                    $($function: {
                        let name = concat!("sqlite3_", stringify!($function), "\0");
                        // SAFETY: this export name is NUL-terminated and the library is loaded.
                        let address = unsafe { GetProcAddress(library.0, name.as_ptr().cast()) };
                        if address.is_null() {
                            return Err(SqliteError::Unavailable);
                        }
                        // SAFETY: the declarations below match the SQLite C API.
                        unsafe { std::mem::transmute::<*mut c_void, $signature>(address) }
                    }),+,
                    _library: library,
                })
            }
        }
    }
}

sqlite_api! {
    open_v2: unsafe extern "C" fn(*const c_char, *mut *mut DatabaseHandle, c_int, *const c_char) -> c_int,
    close: unsafe extern "C" fn(*mut DatabaseHandle) -> c_int,
    busy_timeout: unsafe extern "C" fn(*mut DatabaseHandle, c_int) -> c_int,
    prepare_v2: unsafe extern "C" fn(*mut DatabaseHandle, *const c_char, c_int, *mut *mut StatementHandle, *mut *const c_char) -> c_int,
    bind_int64: unsafe extern "C" fn(*mut StatementHandle, c_int, i64) -> c_int,
    step: unsafe extern "C" fn(*mut StatementHandle) -> c_int,
    column_int64: unsafe extern "C" fn(*mut StatementHandle, c_int) -> i64,
    column_text: unsafe extern "C" fn(*mut StatementHandle, c_int) -> *const u8,
    column_bytes: unsafe extern "C" fn(*mut StatementHandle, c_int) -> c_int,
    finalize: unsafe extern "C" fn(*mut StatementHandle) -> c_int,
}

pub(crate) struct Connection<'a> {
    api: &'a Sqlite,
    handle: *mut DatabaseHandle,
}

impl Sqlite {
    pub(crate) fn open_readonly(&self, path: &Path) -> Result<Connection<'_>, SqliteError> {
        let name = path.to_str().ok_or(SqliteError::OpenFailed)?;
        let name = CString::new(name).map_err(|_| SqliteError::OpenFailed)?;
        Connection::open(self, &name, SQLITE_OPEN_READONLY)
    }

    #[cfg(test)]
    pub(crate) fn open_memory(&self) -> Result<Connection<'_>, SqliteError> {
        Connection::open(self, c":memory:", 2 | 4)
    }
}

impl<'a> Connection<'a> {
    fn open(api: &'a Sqlite, filename: &std::ffi::CStr, flags: c_int) -> Result<Self, SqliteError> {
        let mut handle = std::ptr::null_mut();
        // SAFETY: filename is a valid C string and SQLite initializes the supplied handle.
        let status =
            unsafe { (api.open_v2)(filename.as_ptr(), &mut handle, flags, std::ptr::null()) };
        if handle.is_null() {
            return Err(SqliteError::OpenFailed);
        }
        let connection = Self { api, handle };
        // SQLite supplies a handle even on some open errors, so let Drop clean it up.
        if status != 0 {
            return Err(SqliteError::OpenFailed);
        }
        // SAFETY: the open handle is valid. Keep the UI's database lock wait short.
        if unsafe { (api.busy_timeout)(handle, 120) } != 0 {
            return Err(SqliteError::OpenFailed);
        }
        Ok(connection)
    }

    pub(crate) fn prepare(&self, sql: &str) -> Result<Statement<'_>, SqliteError> {
        let sql = CString::new(sql).map_err(|_| SqliteError::ReadFailed)?;
        let mut handle = std::ptr::null_mut();
        // SAFETY: the connection is open, SQL is NUL terminated and SQLite owns the prepared copy.
        let status = unsafe {
            (self.api.prepare_v2)(
                self.handle,
                sql.as_ptr(),
                -1,
                &mut handle,
                std::ptr::null_mut(),
            )
        };
        if status != 0 || handle.is_null() {
            return Err(SqliteError::ReadFailed);
        }
        Ok(Statement {
            database: self,
            handle,
        })
    }
}

impl Drop for Connection<'_> {
    fn drop(&mut self) {
        // SAFETY: we own the handle and statements borrow the connection.
        unsafe { (self.api.close)(self.handle) };
    }
}

pub(crate) struct Statement<'a> {
    database: &'a Connection<'a>,
    handle: *mut StatementHandle,
}

impl Statement<'_> {
    pub(crate) fn bind_number(&self, index: c_int, value: i64) -> Result<(), SqliteError> {
        // SAFETY: self owns a valid prepared statement.
        match unsafe { (self.database.api.bind_int64)(self.handle, index, value) } {
            0 => Ok(()),
            _ => Err(SqliteError::ReadFailed),
        }
    }

    pub(crate) fn next(&self) -> Result<bool, SqliteError> {
        // SAFETY: self owns a valid prepared statement.
        match unsafe { (self.database.api.step)(self.handle) } {
            SQLITE_ROW => Ok(true),
            SQLITE_DONE => Ok(false),
            _ => Err(SqliteError::ReadFailed),
        }
    }

    pub(crate) fn number(&self, index: c_int) -> i64 {
        // SAFETY: called on a statement positioned at a result row.
        unsafe { (self.database.api.column_int64)(self.handle, index) }
    }

    pub(crate) fn text(&self, index: c_int) -> Option<String> {
        let api = self.database.api;
        // SAFETY: called on a result row. SQLite owns the bytes until the statement advances.
        let text = unsafe { (api.column_text)(self.handle, index) };
        if text.is_null() {
            return None;
        }
        // SAFETY: calling column_bytes after column_text leaves the text buffer valid.
        let size = unsafe { (api.column_bytes)(self.handle, index) };
        let bytes = unsafe { std::slice::from_raw_parts(text, size as usize) };
        Some(String::from_utf8_lossy(bytes).into_owned())
    }
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        // SAFETY: the statement is owned by self and the connection is still open.
        unsafe { (self.database.api.finalize)(self.handle) };
    }
}
