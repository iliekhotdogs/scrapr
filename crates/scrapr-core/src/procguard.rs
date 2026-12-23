//! Make sure a program started by scrapr never outlives it.
//!
//! On Windows a child process keeps running when its parent is terminated,
//! which would leave a headless Chrome behind holding the profile. Every
//! Chrome that scrapr starts is therefore put into a job object that the
//! operating system tears down when the scrapr process goes away, however
//! it ends. Shorter-lived helpers (yt-dlp) get a job of their own, a
//! [`KillGroup`], so that the helper and whatever it started can be ended
//! together.
//!
//! Elsewhere this is a no-op; a leftover browser is cleaned up by the next
//! run instead (see `browser::recover_orphan`).

#[cfg(windows)]
mod imp {
    use std::io;
    use std::os::windows::io::RawHandle;
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    struct Job(HANDLE);

    // SAFETY: a job object handle is a kernel handle that may be used from
    // any thread; the wrapper only ever passes it to thread-safe Win32 calls.
    unsafe impl Send for Job {}
    // SAFETY: as above; there is no interior state besides the handle.
    unsafe impl Sync for Job {}

    /// The job lives for the whole process and is deliberately never
    /// closed: Windows closes the handle at exit, which ends the job.
    static JOB: OnceLock<Option<Job>> = OnceLock::new();

    fn create() -> io::Result<Job> {
        // SAFETY: both arguments may be null (default security, unnamed job).
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `info` is a valid, fully initialised structure of the size
        // passed, and `handle` is the job object created above.
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Job(handle))
    }

    /// A job of its own for one helper process and its children. Closing
    /// it ends every process in it.
    pub struct OwnedJob(Job);

    impl OwnedJob {
        pub fn new() -> io::Result<Self> {
            create().map(Self)
        }

        pub fn add(&self, process: RawHandle) -> io::Result<()> {
            // SAFETY: `self.0.0` is a live job handle and `process` is a live
            // process handle owned by the caller for the duration of the call.
            let ok = unsafe { AssignProcessToJobObject(self.0.0, process as HANDLE) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }

    impl Drop for OwnedJob {
        fn drop(&mut self) {
            // SAFETY: the handle was created by `create` and is closed exactly
            // once, here. The job has KILL_ON_JOB_CLOSE set, so this ends the
            // processes in it.
            unsafe {
                CloseHandle(self.0.0);
            }
        }
    }

    pub fn tie_to_this_process(process: RawHandle) -> io::Result<()> {
        let job = JOB.get_or_init(|| match create() {
            Ok(job) => Some(job),
            Err(e) => {
                tracing::debug!("cannot create a job object: {e}");
                None
            }
        });
        let Some(job) = job else {
            return Err(io::Error::other("no job object available"));
        };
        // SAFETY: `job.0` is a live job handle and `process` is a live
        // process handle owned by the caller for the duration of the call.
        let ok = unsafe { AssignProcessToJobObject(job.0, process as HANDLE) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// A helper process together with everything it starts. Dropping the group
/// ends them all; so does the end of the scrapr process, however it ends.
///
/// On Windows this is a job object. Elsewhere it does nothing: the caller
/// kills the helper itself.
pub struct KillGroup {
    #[cfg(windows)]
    job: Option<imp::OwnedJob>,
}

impl KillGroup {
    /// A group holding `child`. Best effort: a failure is logged and the
    /// group is then empty.
    pub fn of(child: &tokio::process::Child) -> Self {
        #[cfg(windows)]
        {
            let job = match imp::OwnedJob::new() {
                Ok(job) => match child.raw_handle().map(|h| job.add(h)) {
                    Some(Ok(())) => Some(job),
                    Some(Err(e)) => {
                        tracing::debug!("could not put the helper process into a job: {e}");
                        None
                    }
                    None => None,
                },
                Err(e) => {
                    tracing::debug!("cannot create a job object: {e}");
                    None
                }
            };
            Self { job }
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            Self {}
        }
    }

    /// End every process in the group now.
    pub fn kill(self) {
        #[cfg(windows)]
        drop(self.job);
    }
}

/// Start `command` as a process of its own that keeps running when this one
/// (and the terminal it is in) goes away. The caller sets its streams.
pub fn spawn_detached(command: &mut std::process::Command) -> std::io::Result<u32> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
        use windows_sys::Win32::System::Threading::{
            CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
        };
        // Every inheritable handle goes to a child, asked for or not. If
        // ours are pipes, whoever reads them would wait for the end of the
        // new process instead of the end of this one.
        for handle in [
            std::io::stdin().as_raw_handle(),
            std::io::stdout().as_raw_handle(),
            std::io::stderr().as_raw_handle(),
        ] {
            if !handle.is_null() {
                // SAFETY: a standard handle of this process; the call only
                // clears a flag on it, and fails harmlessly if it is stale.
                unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
            }
        }
        // Not every job lets its processes leave it; then stay in it.
        let flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
        command.creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB);
        if let Ok(child) = command.spawn() {
            return Ok(child.id());
        }
        command.creation_flags(flags);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command.spawn().map(|child| child.id())
}

/// Tie a child process to the lifetime of this process. Best effort: a
/// failure is logged and otherwise ignored.
pub fn tie_child(child: &tokio::process::Child) {
    #[cfg(windows)]
    {
        match child.raw_handle() {
            Some(handle) => {
                if let Err(e) = imp::tie_to_this_process(handle) {
                    tracing::debug!("could not tie the browser process to scrapr: {e}");
                }
            }
            None => tracing::debug!("the browser process has already exited"),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = child;
    }
}
