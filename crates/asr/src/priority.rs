//! Low priority for transcription that runs during a call: the call app and
//! the recording always come first, the transcript just lags a little.

use std::thread::{self, JoinHandle};

/// Lowers the priority of the thread that calls it.
pub fn lower_this_thread() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST};
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
    }
    #[cfg(target_os = "macos")]
    unsafe {
        // "Utility": long work the user isn't waiting on right now.
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
    #[cfg(target_os = "linux")]
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, 10);
    }
}

/// Starts ONNX Runtime's worker threads at low priority.
pub struct LowPriority;

impl ort::environment::ThreadManager for LowPriority {
    type Thread = JoinHandle<()>;

    fn create(&self, work: impl FnOnce() + Send + 'static) -> ort::Result<Self::Thread> {
        thread::Builder::new()
            .name("notizli-asr-live".into())
            .spawn(move || {
                lower_this_thread();
                work();
            })
            .map_err(|e| ort::Error::new(e.to_string()))
    }

    fn join(thread: Self::Thread) -> ort::Result<()> {
        let _ = thread.join();
        Ok(())
    }
}
