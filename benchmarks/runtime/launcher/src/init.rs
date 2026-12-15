use crate::plan::Plan;
use rustix::{
    io::{Errno, Result},
    process, stdio, system,
    thread::{self, CapabilitySet, CapabilitySets, UnshareFlags},
};
use std::{fs::File, os::fd::AsFd};

fn syscall(result: libc::c_long) -> Result<()> {
    if result == -1 {
        Err(Errno::from_io_error(&std::io::Error::last_os_error()).unwrap())
    } else {
        Ok(())
    }
}

fn confine(last_cap: u32, plan: &Plan, filter: &'static [u8]) -> Result<()> {
    thread::set_thread_groups(&[])?;
    thread::clear_ambient_capability_set()?;
    for cap in 0..=last_cap {
        thread::remove_capability_from_bounding_set(CapabilitySet::from_bits_retain(1 << cap))?;
    }
    thread::set_thread_gid(thread::Gid::from_raw(plan.gid))?;
    thread::set_thread_uid(thread::Uid::from_raw(plan.uid))?;
    let empty = CapabilitySet::empty();
    thread::set_capabilities(
        None,
        CapabilitySets {
            permitted: empty,
            effective: empty,
            inheritable: empty,
        },
    )?;
    thread::set_no_new_privs(true)?;

    let program = libc::sock_fprog {
        len: (filter.len() / size_of::<libc::sock_filter>()) as u16,
        filter: filter.as_ptr().cast_mut().cast(),
    };
    // SAFETY: the kernel copies the native BPF bytes from a static buffer.
    unsafe {
        syscall(libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            0,
            &program,
        ))
    }
}

pub struct Setup {
    pub input: File,
    pub output: File,
    pub errors: File,
    pub net: File,
}

pub enum Context<'a> {
    Init(&'a Setup),
    Exec(&'a std::os::fd::OwnedFd, &'a std::os::fd::OwnedFd),
}

pub fn exec(
    last_cap: u32,
    plan: &Plan,
    setup: Context<'_>,
    error_fd: u32,
    filter: &'static [u8],
) -> Result<()> {
    process::setsid()?;
    // SAFETY: restore the normal pipe behavior Rust changed at startup.
    if unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) } == libc::SIG_ERR {
        return Err(Errno::from_io_error(&std::io::Error::last_os_error()).unwrap());
    }
    match setup {
        Context::Init(setup) => {
            stdio::dup2_stdin(&setup.input)?;
            stdio::dup2_stdout(&setup.output)?;
            stdio::dup2_stderr(&setup.errors)?;
            thread::move_into_link_name_space(
                setup.net.as_fd(),
                Some(thread::LinkNameSpaceType::Network),
            )?;
            // SAFETY: single-threaded child. Root the namespace at the leaf it
            // already occupies, never at the launcher's parent cgroup.
            unsafe { thread::unshare_unsafe(UnshareFlags::NEWCGROUP)? };
            system::sethostname(plan.hostname.as_bytes())?;
            crate::mounts::prepare(plan)?;
        }
        Context::Exec(pidfd, _) => {
            // Join the cgroup namespace only after CLONE_INTO_CGROUP. Joining
            // earlier would hide the source cgroup from the kernel's move check.
            use thread::ThreadNameSpaceType as Ns;
            thread::move_into_thread_name_spaces(
                pidfd.as_fd(),
                Ns::MOUNT
                    | Ns::NETWORK
                    | Ns::HOST_NAME_AND_NIS_DOMAIN_NAME
                    | Ns::INTER_PROCESS_COMMUNICATION
                    | Ns::CONTROL_GROUP,
            )?;
            process::chdir(c"/")?;
        }
    }
    process::umask(rustix::fs::Mode::from_bits_retain(plan.umask));
    confine(last_cap, plan, filter)?;
    if let Context::Exec(_, owner) = setup {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        // A cancelled health check must not outlive its exec helper. Arm
        // after changing credentials, then close the death-before-arm race.
        process::set_parent_process_death_signal(Some(process::Signal::KILL))?;
        if poll(
            &mut [PollFd::new(owner, PollFlags::IN)],
            Some(&Timespec::default()),
        )? != 0
        {
            return Err(Errno::CANCELED);
        }
    }
    // Close, don't just mark CLOEXEC. No untrusted cwd or executable path
    // may resolve /proc/self/fd links to the anchor before the exec boundary.
    // SAFETY: this child owns a private fd table. Nothing below may use or
    // drop the inherited handles. On error the caller uses only the CLOEXEC
    // status socket and calls _exit, skipping all parent destructors.
    unsafe {
        if error_fd > 3 {
            syscall(libc::syscall(libc::SYS_close_range, 3_u32, error_fd - 1, 0))?;
        }
        syscall(libc::syscall(
            libc::SYS_close_range,
            error_fd + 1,
            u32::MAX,
            0,
        ))?;
    }
    process::chdir(plan.cwd.as_c_str())?;
    // SAFETY: the plan owns all argument and environment strings and both
    // pointer arrays are null terminated. No launcher environment is copied.
    unsafe {
        libc::execve(
            plan.args.pointers[0],
            plan.args.pointers.as_ptr(),
            plan.env.pointers.as_ptr(),
        );
    }
    Err(Errno::from_io_error(&std::io::Error::last_os_error()).unwrap())
}
