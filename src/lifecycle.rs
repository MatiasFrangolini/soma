use crate::model::Store;
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::{
    Foundation::*,
    System::{JobObjects::*, Threading::*},
};

fn in_job() -> Option<bool> {
    let mut result = 0;
    unsafe {
        (IsProcessInJob(GetCurrentProcess(), std::ptr::null_mut(), &mut result) != 0)
            .then_some(result != 0)
    }
}

fn kill_on_close() -> Option<bool> {
    unsafe {
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        (QueryInformationJobObject(
            std::ptr::null_mut(),
            JobObjectExtendedLimitInformation,
            &mut info as *mut _ as *mut _,
            std::mem::size_of_val(&info) as u32,
            std::ptr::null_mut(),
        ) != 0)
            .then_some(
                info.BasicLimitInformation.LimitFlags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE != 0,
            )
    }
}

pub fn launch(exe: &Path, store: &Store) -> std::io::Result<()> {
    let args = format!(
        "--cli-owner --data-dir \"{}\" --launcher-pid {}",
        store.home.display(),
        std::process::id()
    );
    if in_job() == Some(true) {
        match crate::launch_with_flags(
            exe,
            &format!("{args} --breakaway-requested"),
            CREATE_BREAKAWAY_FROM_JOB,
        ) {
            Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
                return crate::launch_windowed(exe, &format!("{args} --breakaway-denied"));
            }
            result => return result,
        }
    }
    crate::launch_windowed(exe, &args)
}

pub fn event(home: &Path, kind: &str, details: Value) {
    let path = home.join("logs/owner.jsonl");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let record = json!({"ts_ms":now,"pid":std::process::id(),"event":kind,"details":details});
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(format!("{record}\n").as_bytes());
    }
}

pub struct Session(PathBuf);

pub fn start(store: &Store, temporary: bool) -> Session {
    // Only the mutex holder rotates the file and updates the active owner marker.
    let home = &store.home;
    let logs = home.join("logs");
    let _ = fs::create_dir_all(&logs);
    let path = logs.join("owner.jsonl");
    if fs::metadata(&path).is_ok_and(|m| m.len() >= 1024 * 1024) {
        let _ = fs::rename(path, logs.join("owner.previous.jsonl"));
    }
    let marker = logs.join("owner.active");
    if let Some(pid) = fs::read_to_string(&marker)
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
    {
        event(home, "previous_exit_unrecorded", json!({"owner_pid":pid}));
    }
    let _ = fs::write(marker, std::process::id().to_string());
    let launcher = std::env::args()
        .skip_while(|s| s != "--launcher-pid")
        .nth(1)
        .and_then(|s| s.parse::<u32>().ok());
    event(
        home,
        "start",
        json!({"temporary":temporary, "version":env!("CARGO_PKG_VERSION"),
        "in_job":in_job(), "kill_on_close":kill_on_close(), "launcher_pid":launcher,
        "breakaway": if std::env::args().any(|s| s=="--breakaway-denied") { "denied" }
            else if std::env::args().any(|s| s=="--breakaway-requested") { "accepted" } else { "none" }}),
    );
    let previous = std::panic::take_hook();
    let root = home.clone();
    std::panic::set_hook(Box::new(move |info| {
        // Panic text may include application output or environment values.
        event(
            &root,
            "panic",
            json!({"location":info.location().map(|l| l.to_string())}),
        );
        previous(info);
    }));
    Session(home.clone())
}

impl Session {
    pub fn finish(self, reason: &str) {
        event(&self.0, "exit", json!({"reason":reason}));
        let _ = fs::remove_file(self.0.join("logs/owner.active"));
    }
}

// An abruptly terminated owner cannot write its own exit code. A waiting CLI
// keeps the original process handle so PID reuse cannot change the observation.
pub struct Observer<'a> {
    home: &'a Path,
    pid: u32,
    handle: HANDLE,
}
impl<'a> Observer<'a> {
    pub fn new(home: &'a Path, pid: u32) -> Self {
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        Self { home, pid, handle }
    }
}
impl Drop for Observer<'_> {
    fn drop(&mut self) {
        if self.handle.is_null() {
            return;
        }
        unsafe {
            let mut code = 0;
            if WaitForSingleObject(self.handle, 0) == WAIT_OBJECT_0
                && GetExitCodeProcess(self.handle, &mut code) != 0
            {
                event(
                    self.home,
                    "exit_observed",
                    json!({"owner_pid":self.pid,"exit_code":code,"hex":format!("0x{code:08X}")}),
                );
            }
            CloseHandle(self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn observer_records_exit_code_after_process_exit() {
        let home = std::env::temp_dir().join(format!(
            "soma-observer-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&home).unwrap();
        fs::create_dir(home.join("logs")).unwrap();
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/d", "/q"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let observer = Observer::new(&home, child.id());
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"exit 42\r\n")
            .unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(42));
        drop(observer);
        let record: Value =
            serde_json::from_slice(&fs::read(home.join("logs/owner.jsonl")).unwrap()).unwrap();
        assert_eq!(record["details"]["exit_code"], 42);
        assert_eq!(record["details"]["owner_pid"], child.id());
        fs::remove_dir_all(home).unwrap();
    }
}
