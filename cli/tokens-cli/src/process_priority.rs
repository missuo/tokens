//! Undoes the low priority Windows Task Scheduler gives the autosubmit task.
//!
//! `schtasks /Create` has no priority option, so the task runs at the default,
//! 7. That lowers a run's disk and memory priority along with its CPU priority,
//! and on a busy PC a scan that takes seconds by hand can take many minutes.
//!
//! The run raises itself instead of changing the task, which it may not be
//! allowed to do: a task registered from an elevated terminal belongs to
//! Administrators, while its runs have the user's limited rights.

use std::ffi::c_void;
use std::io;

const NORMAL_PRIORITY_CLASS: u32 = 0x20;
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x4000;

// `PROCESSINFOCLASS` values, each with what a program started by hand has.
// Windows has no documented function for the disk priority of a process.
const PROCESS_IO_PRIORITY: u32 = 33;
const NORMAL_IO_PRIORITY: u32 = 2;
const PROCESS_PAGE_PRIORITY: u32 = 39;
const NORMAL_PAGE_PRIORITY: u32 = 5;

extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn GetPriorityClass(process: *mut c_void) -> u32;
    fn SetPriorityClass(process: *mut c_void, priority_class: u32) -> i32;
}

#[link(name = "ntdll")]
extern "system" {
    fn NtSetInformationProcess(
        process: *mut c_void,
        information_class: u32,
        information: *const c_void,
        information_length: u32,
    ) -> i32;
}

/// Give this process normal priority if its CPU class is below normal, which is
/// what Task Scheduler's default makes it.
///
/// A task set to 8 and a run started from a below-normal shell have that class
/// too, so they are raised as well. Best-effort: a run works without this, only
/// slower.
pub fn raise_scheduled_run() {
    if let Err(err) = raise_below_normal(unsafe { GetCurrentProcess() }) {
        eprintln!("Could not raise the priority of this run: {err}");
    }
}

/// "Idle" stays: Task Scheduler gives it only to a task set to 9 or 10.
fn raise_below_normal(process: *mut c_void) -> io::Result<()> {
    if unsafe { GetPriorityClass(process) } != BELOW_NORMAL_PRIORITY_CLASS {
        return Ok(());
    }
    if unsafe { SetPriorityClass(process, NORMAL_PRIORITY_CLASS) } == 0 {
        return Err(io::Error::last_os_error());
    }
    set_information(process, PROCESS_IO_PRIORITY, NORMAL_IO_PRIORITY)?;
    set_information(process, PROCESS_PAGE_PRIORITY, NORMAL_PAGE_PRIORITY)
}

fn set_information(process: *mut c_void, class: u32, value: u32) -> io::Result<()> {
    let status = unsafe {
        NtSetInformationProcess(
            process,
            class,
            (&value as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    if status < 0 {
        return Err(io::Error::other(format!("NTSTATUS {status:#010x}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::io::AsRawHandle;
    use std::process::{Command, Stdio};

    const IDLE_PRIORITY_CLASS: u32 = 0x40;

    #[link(name = "ntdll")]
    extern "system" {
        fn NtQueryInformationProcess(
            process: *mut c_void,
            information_class: u32,
            information: *mut c_void,
            information_length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    fn information(process: *mut c_void, class: u32) -> u32 {
        let mut value = 0u32;
        let status = unsafe {
            NtQueryInformationProcess(
                process,
                class,
                (&mut value as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
                std::ptr::null_mut(),
            )
        };
        assert!(status >= 0, "NTSTATUS {status:#010x}");
        value
    }

    /// Start a process with this CPU class, disk and memory priority, and
    /// return what it has after the raise.
    fn after_raise(class: u32, io: u32, page: u32) -> (u32, u32, u32) {
        let mut child = Command::new("cmd")
            .args(["/D", "/C", "pause"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let process = child.as_raw_handle();
        assert_ne!(unsafe { SetPriorityClass(process, class) }, 0);
        set_information(process, PROCESS_IO_PRIORITY, io).unwrap();
        set_information(process, PROCESS_PAGE_PRIORITY, page).unwrap();

        raise_below_normal(process).unwrap();
        let after = (
            unsafe { GetPriorityClass(process) },
            information(process, PROCESS_IO_PRIORITY),
            information(process, PROCESS_PAGE_PRIORITY),
        );
        child.kill().unwrap();
        child.wait().unwrap();
        after
    }

    #[test]
    fn raises_the_default_of_a_scheduled_task() {
        assert_eq!(
            after_raise(BELOW_NORMAL_PRIORITY_CLASS, 1, 2),
            (NORMAL_PRIORITY_CLASS, 2, 5)
        );
    }

    #[test]
    fn leaves_normal_and_idle_alone() {
        for before in [(NORMAL_PRIORITY_CLASS, 2, 3), (IDLE_PRIORITY_CLASS, 0, 1)] {
            assert_eq!(after_raise(before.0, before.1, before.2), before);
        }
    }
}
