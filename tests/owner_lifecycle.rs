use serde_json::Value;
use std::{fs, path::Path, process::Command, time::Duration};
use windows_sys::Win32::{
    Foundation::*,
    System::{JobObjects::*, Threading::*},
};

fn cli(home: &Path, args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_soma-cli"))
        .env("SOMA_HOME", home)
        .args(args)
        .output()
        .unwrap();
    serde_json::from_slice(&output.stdout).unwrap()
}

fn events(home: &Path) -> Vec<Value> {
    fs::read_to_string(home.join("logs/owner.jsonl"))
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect()
}

#[test]
#[ignore = "invoked in a dedicated child process by launcher_exit_and_recovery"]
fn launcher() {
    let name = std::env::var_os("SOMA_TEST_LAUNCHER_JOB").unwrap();
    unsafe {
        let job = OpenJobObjectW(
            0x0001, // JOB_OBJECT_ASSIGN_PROCESS
            0,
            soma::wide(name.to_str().unwrap()).as_ptr(),
        );
        assert!(!job.is_null());
        assert_ne!(AssignProcessToJobObject(job, GetCurrentProcess()), 0);
        CloseHandle(job);
    }
    let home = std::env::var_os("SOMA_HOME").unwrap();
    let response = cli(Path::new(&home), &["run", "--project", "missing"]);
    assert_eq!(response["owner"]["temporary"], true, "{response}");
}

#[test]
fn launcher_exit_and_recovery() {
    for allow in [true, false] {
        let name = format!(
            "soma-test-{}-{allow}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let home = std::env::temp_dir().join(&name);
        fs::create_dir(&home).unwrap();
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), soma::wide(&name).as_ptr());
            assert!(!job.is_null());
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if allow {
                info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_BREAKAWAY_OK;
            }
            assert_ne!(
                SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const _,
                    std::mem::size_of_val(&info) as u32
                ),
                0
            );
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact", "launcher", "--nocapture"])
                .env("SOMA_HOME", &home)
                .env("SOMA_TEST_LAUNCHER_JOB", &name)
                .status()
                .unwrap();
            assert!(status.success());
            let pid = events(&home)[0]["pid"].as_u64().unwrap() as u32;
            let owner = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            assert!(!owner.is_null());
            CloseHandle(job);
            if !allow {
                assert_eq!(WaitForSingleObject(owner, 5000), WAIT_OBJECT_0);
            }
            CloseHandle(owner);
        }
        let start = events(&home).remove(0);
        println!("{start}");
        assert_eq!(
            start["details"]["breakaway"],
            if allow { "accepted" } else { "denied" }
        );
        if allow {
            assert_eq!(cli(&home, &["status"])["owner"]["pid"], start["pid"]);
        } else {
            let new = cli(&home, &["run", "--project", "missing"]);
            assert!(new["owner"]["pid"].is_number());
            assert_ne!(new["owner"]["pid"], start["pid"]);
            assert!(events(&home)
                .iter()
                .any(|e| e["event"] == "previous_exit_unrecorded"
                    && e["details"]["owner_pid"] == start["pid"]));
            cli(&home, &["close"]);
        }
        for _ in 0..100 {
            if !home.join("logs/owner.active").exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            events(&home).last().unwrap()["details"]["reason"],
            if allow { "idle" } else { "close" }
        );
        fs::remove_dir_all(home).unwrap();
    }
}
