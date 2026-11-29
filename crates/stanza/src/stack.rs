#[cfg(target_os = "macos")]
pub fn thread_stack() -> Option<usize> {
    let size = unsafe { libc::pthread_get_stacksize_np(libc::pthread_self()) };
    (size > 0).then_some(size)
}

#[cfg(target_os = "linux")]
pub fn thread_stack() -> Option<usize> {
    let mut attributes = std::mem::MaybeUninit::<libc::pthread_attr_t>::uninit();
    let mut size = 0;
    unsafe {
        // musl reports only the main thread's mapped stack, so the main thread reads its limit.
        let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
        if libc::syscall(libc::SYS_gettid) == libc::getpid() as libc::c_long
            && libc::getrlimit(libc::RLIMIT_STACK, limit.as_mut_ptr()) == 0
            && limit.assume_init().rlim_cur != libc::RLIM_INFINITY
        {
            return usize::try_from(limit.assume_init().rlim_cur).ok();
        }

        if libc::pthread_getattr_np(libc::pthread_self(), attributes.as_mut_ptr()) != 0 {
            return None;
        }

        let read = libc::pthread_attr_getstacksize(attributes.as_ptr(), &mut size);
        libc::pthread_attr_destroy(attributes.as_mut_ptr());
        (read == 0 && size > 0).then_some(size)
    }
}
