use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::path::Path;
use std::ptr;

#[repr(C)]
struct Sqlite3 {
    _private: [u8; 0],
}

#[repr(C)]
struct Sqlite3Stmt {
    _private: [u8; 0],
}

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
const SQLITE_OPEN_URI: c_int = 0x0000_0040;

extern "C" {
    fn sqlite3_open_v2(
        filename: *const c_char,
        pp_db: *mut *mut Sqlite3,
        flags: c_int,
        z_vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close_v2(db: *mut Sqlite3) -> c_int;
    fn sqlite3_busy_timeout(db: *mut Sqlite3, ms: c_int) -> c_int;
    fn sqlite3_prepare_v2(
        db: *mut Sqlite3,
        z_sql: *const c_char,
        n_byte: c_int,
        pp_stmt: *mut *mut Sqlite3Stmt,
        pz_tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_bind_int64(stmt: *mut Sqlite3Stmt, idx: c_int, val: i64) -> c_int;
    fn sqlite3_step(stmt: *mut Sqlite3Stmt) -> c_int;
    fn sqlite3_column_int64(stmt: *mut Sqlite3Stmt, i_col: c_int) -> i64;
    fn sqlite3_column_text(stmt: *mut Sqlite3Stmt, i_col: c_int) -> *const u8;
    fn sqlite3_column_bytes(stmt: *mut Sqlite3Stmt, i_col: c_int) -> c_int;
    fn sqlite3_finalize(stmt: *mut Sqlite3Stmt) -> c_int;
    fn sqlite3_errmsg(db: *mut Sqlite3) -> *const c_char;
}

pub type OpencodeMessageRow = (String, i64, Option<String>, String);

pub struct ReadOnlyDb {
    db: *mut Sqlite3,
}

impl ReadOnlyDb {
    pub fn open_readonly(path: &Path) -> Result<Self, String> {
        let uri = format!("file:{}?mode=ro", path.to_string_lossy());
        let c_uri = CString::new(uri).map_err(|e| format!("invalid path: {e}"))?;
        let mut db: *mut Sqlite3 = ptr::null_mut();
        let rc = unsafe {
            sqlite3_open_v2(
                c_uri.as_ptr(),
                &mut db,
                SQLITE_OPEN_READONLY | SQLITE_OPEN_URI,
                ptr::null(),
            )
        };
        if rc != SQLITE_OK {
            let msg = if !db.is_null() {
                let err = unsafe { CStr::from_ptr(sqlite3_errmsg(db)) }
                    .to_string_lossy()
                    .into_owned();
                unsafe { sqlite3_close_v2(db) };
                err
            } else {
                format!("sqlite3_open_v2 failed with code {rc}")
            };
            return Err(msg);
        }
        let handle = Self { db };
        // Match the existing reader when OpenCode is briefly holding a lock.
        if unsafe { sqlite3_busy_timeout(db, 5000) } != SQLITE_OK {
            return Err(handle.errmsg());
        }
        Ok(handle)
    }

    fn errmsg(&self) -> String {
        unsafe { CStr::from_ptr(sqlite3_errmsg(self.db)) }
            .to_string_lossy()
            .into_owned()
    }

    pub fn query_table_names(&self) -> Result<Vec<String>, String> {
        let sql = "SELECT name FROM sqlite_master WHERE type='table' AND name IN ('message', 'session_message')";
        let stmt = self.prepare(sql)?;
        let mut out = Vec::new();
        loop {
            let rc = unsafe { sqlite3_step(stmt.stmt) };
            if rc == SQLITE_ROW {
                if let Some(name) = stmt.col_str(0) {
                    out.push(name);
                }
            } else if rc == SQLITE_DONE {
                break;
            } else {
                return Err(self.errmsg());
            }
        }
        Ok(out)
    }

    pub fn query_exists_after(&self, sql: &str, now_ms: i64) -> Result<bool, String> {
        let stmt = self.prepare(sql)?;
        stmt.bind_i64(1, now_ms)?;
        let rc = unsafe { sqlite3_step(stmt.stmt) };
        if rc == SQLITE_ROW {
            Ok(unsafe { sqlite3_column_int64(stmt.stmt, 0) } != 0)
        } else if rc == SQLITE_DONE {
            Ok(false)
        } else {
            Err(self.errmsg())
        }
    }

    /// Consume messages in query order. Keep at most one raw payload in Rust.
    pub fn visit_opencode_messages(
        &self,
        sql: &str,
        cutoff_ms: i64,
        now_ms: i64,
        mut visit: impl FnMut(OpencodeMessageRow),
    ) -> Result<(), String> {
        let stmt = self.prepare(sql)?;
        stmt.bind_i64(1, cutoff_ms)?;
        stmt.bind_i64(2, now_ms)?;
        loop {
            let rc = unsafe { sqlite3_step(stmt.stmt) };
            if rc == SQLITE_ROW {
                let session_id = stmt.col_str(0).unwrap_or_default();
                let time_created = unsafe { sqlite3_column_int64(stmt.stmt, 1) };
                let msg_type = stmt.col_str(2);
                let data = stmt.col_str(3).unwrap_or_default();
                visit((session_id, time_created, msg_type, data));
            } else if rc == SQLITE_DONE {
                break;
            } else {
                return Err(self.errmsg());
            }
        }
        Ok(())
    }

    fn prepare(&self, sql: &str) -> Result<Stmt<'_>, String> {
        let c_sql = CString::new(sql).map_err(|e| format!("invalid sql: {e}"))?;
        let mut stmt: *mut Sqlite3Stmt = ptr::null_mut();
        let rc = unsafe {
            sqlite3_prepare_v2(
                self.db,
                c_sql.as_ptr(),
                -1,
                &mut stmt,
                ptr::null_mut(),
            )
        };
        if rc != SQLITE_OK || stmt.is_null() {
            return Err(self.errmsg());
        }
        Ok(Stmt { db: self, stmt })
    }
}

impl Drop for ReadOnlyDb {
    fn drop(&mut self) {
        if !self.db.is_null() {
            unsafe {
                let _ = sqlite3_close_v2(self.db);
            }
            self.db = ptr::null_mut();
        }
    }
}

struct Stmt<'a> {
    db: &'a ReadOnlyDb,
    stmt: *mut Sqlite3Stmt,
}

impl<'a> Stmt<'a> {
    fn bind_i64(&self, idx: c_int, val: i64) -> Result<(), String> {
        let rc = unsafe { sqlite3_bind_int64(self.stmt, idx, val) };
        if rc != SQLITE_OK {
            return Err(self.db.errmsg());
        }
        Ok(())
    }

    fn col_str(&self, col: c_int) -> Option<String> {
        let ptr = unsafe { sqlite3_column_text(self.stmt, col) };
        if ptr.is_null() {
            return None;
        }
        let len = unsafe { sqlite3_column_bytes(self.stmt, col) };
        if len < 0 {
            return None;
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
        Some(String::from_utf8_lossy(slice).into_owned())
    }
}

impl Drop for Stmt<'_> {
    fn drop(&mut self) {
        if !self.stmt.is_null() {
            unsafe {
                let _ = sqlite3_finalize(self.stmt);
            }
            self.stmt = ptr::null_mut();
        }
    }
}

// Keep c_void imported if needed in future; silence unused warning.
const _: Option<*const c_void> = None;
