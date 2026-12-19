//! Windows Job Object guard with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
//!
//! Attaching a spawned child shell to an anonymous Win32 Job Object ensures
//! the Windows kernel atomically terminates the entire descendant tree —
//! including detached or orphaned grandchildren such as headless Chromium
//! (`chrome.exe --headless`, GPU/renderer/crashpad children) whose
//! intermediate shell/node parent already exited — as soon as the guard drops
//! or the LMcode host process exits/crashes.

#![cfg(windows)]

use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::null_mut;

type Handle = *mut c_void;
type Bool = i32;

const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
const PROCESS_SET_QUOTA: u32 = 0x0100;
const PROCESS_TERMINATE: u32 = 0x0001;

#[repr(C)]
struct JobObjectBasicLimitInformation {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[repr(C)]
struct IoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[repr(C)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateJobObjectW(job_attributes: *mut c_void, name: *const u16) -> Handle;
    fn SetInformationJobObject(
        job: Handle,
        info_class: u32,
        info: *const c_void,
        info_len: u32,
    ) -> Bool;
    fn OpenProcess(desired_access: u32, inherit_handle: Bool, process_id: u32) -> Handle;
    fn AssignProcessToJobObject(job: Handle, process: Handle) -> Bool;
    fn CloseHandle(object: Handle) -> Bool;
}

/// RAII handle to an anonymous Windows Job Object configured with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. Dropping this guard closes the job
/// handle and causes the Windows kernel to terminate all processes assigned to
/// the job and all of their descendants.
pub(crate) struct WinJobGuard {
    handle: isize,
}

impl WinJobGuard {
    /// Create a kill-on-close Job Object and assign `pid` to it.
    ///
    /// Returns `None` if the process has already exited or the OS rejects job
    /// assignment (for example inside a restricted nested job environment),
    /// allowing callers to fall back gracefully to `taskkill /T /F`.
    pub(crate) fn assign(pid: u32) -> Option<Self> {
        if pid == 0 {
            return None;
        }
        unsafe {
            let job = CreateJobObjectW(null_mut(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let guard = Self {
                handle: job as isize,
            };

            let mut info: JobObjectExtendedLimitInformation = zeroed();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&raw const info).cast::<c_void>(),
                size_of::<JobObjectExtendedLimitInformation>() as u32,
            );
            if ok == 0 {
                return None;
            }

            let proc_handle = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if proc_handle.is_null() {
                return None;
            }
            let assigned = AssignProcessToJobObject(job, proc_handle);
            CloseHandle(proc_handle);
            if assigned == 0 {
                return None;
            }
            Some(guard)
        }
    }
}

impl Drop for WinJobGuard {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe {
                CloseHandle(self.handle as Handle);
            }
            self.handle = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::Duration;

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn extended_limit_info_matches_win64_abi_size() {
        assert_eq!(size_of::<JobObjectBasicLimitInformation>(), 64);
        assert_eq!(size_of::<IoCounters>(), 48);
        assert_eq!(size_of::<JobObjectExtendedLimitInformation>(), 144);
    }

    #[test]
    fn dropping_job_guard_kills_surviving_grandchild_after_parent_exits() {
        // Spawn a parent PowerShell process that launches a detached child
        // sleeping for 30s, prints the child's PID, and exits immediately.
        let parent = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$p = Start-Process -FilePath powershell.exe -ArgumentList '-NoProfile','-NonInteractive','-Command','Start-Sleep -Seconds 30' -WindowStyle Hidden -PassThru; Write-Output $p.Id",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn parent powershell");

        let guard = WinJobGuard::assign(parent.id())
            .expect("WinJobGuard::assign should succeed on Windows");

        let output = parent.wait_with_output().expect("wait for parent");
        let child_pid: u32 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .expect("grandchild PID printed by parent");

        // Confirm the grandchild is alive even though its parent already exited.
        let alive_before = is_pid_alive(child_pid);
        assert!(
            alive_before,
            "grandchild {child_pid} should be alive before dropping WinJobGuard"
        );

        // Dropping the job handle must atomically terminate the grandchild.
        drop(guard);

        let mut exited = false;
        for _ in 0..30 {
            if !is_pid_alive(child_pid) {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            exited,
            "grandchild {child_pid} should have been terminated when WinJobGuard dropped"
        );
    }

    fn is_pid_alive(pid: u32) -> bool {
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetExitCodeProcess(process: Handle, exit_code: *mut u32) -> Bool;
        }

        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return false;
            }
            let mut exit_code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &raw mut exit_code);
            CloseHandle(handle);
            ok != 0 && exit_code == STILL_ACTIVE
        }
    }
}
