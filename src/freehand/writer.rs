//! FreeHand opens session.lock for writing only for the lifetime of submit().
//! A second client watching the same session opens it read-only. Check only
//! processes already identified by hooks, and only on a contested turn.

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::fs::MetadataExt;

#[cfg(target_os = "linux")]
pub(super) fn holds_lock(pid: u32, lock: &std::fs::Metadata) -> bool {
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return false;
    };
    fds.flatten().any(|fd| {
        std::fs::metadata(fd.path()).is_ok_and(|m| m.ino() == lock.ino() && m.dev() == lock.dev())
            && std::fs::read_to_string(format!(
                "/proc/{pid}/fdinfo/{}",
                fd.file_name().to_string_lossy()
            ))
            .is_ok_and(|info| {
                info.lines()
                    .any(|line| line.starts_with("lock:") && line.contains("WRITE"))
            })
    })
}

#[cfg(target_os = "macos")]
pub(super) fn holds_lock(pid: u32, lock: &std::fs::Metadata) -> bool {
    use std::mem::{size_of, size_of_val, MaybeUninit};

    // sys/proc_info.h. Darwin F_GETLK reports pid -1 for flock locks.
    const PROC_PIDFDVNODEINFO: i32 = 1;
    const FWRITE: u32 = 2;
    #[repr(C)]
    struct VnodeFdInfo {
        open_flags: u32,
        status: u32,
        offset: libc::off_t,
        kind: i32,
        guard_flags: u32,
        vnode: libc::vnode_info,
    }

    let mut fds = [libc::proc_fdinfo {
        proc_fd: 0,
        proc_fdtype: 0,
    }; 1024];
    // SAFETY: the kernel receives the exact byte capacity of a writable
    // proc_fdinfo array. Only complete records in the returned range are used.
    let bytes = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            size_of_val(&fds) as i32,
        )
    };
    fds.iter()
        .take(bytes.max(0) as usize / size_of::<libc::proc_fdinfo>())
        .filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32)
        .any(|fd| {
            let mut info = MaybeUninit::<VnodeFdInfo>::uninit();
            let len = size_of::<VnodeFdInfo>() as i32;
            // SAFETY: this is the vnode_fdinfo layout for the requested
            // flavor. A closed descriptor or a short result is ignored.
            let info = unsafe {
                if libc::proc_pidfdinfo(
                    pid as i32,
                    fd.proc_fd,
                    PROC_PIDFDVNODEINFO,
                    info.as_mut_ptr().cast(),
                    len,
                ) != len
                {
                    return false;
                }
                info.assume_init()
            };
            let stat = info.vnode.vi_stat;
            info.open_flags & FWRITE != 0
                && stat.vst_ino == lock.ino()
                && u64::from(stat.vst_dev) == lock.dev()
        })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn holds_lock(_: u32, _: &std::fs::Metadata) -> bool {
    false
}
