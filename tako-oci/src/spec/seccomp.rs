//! Fixed allowlist for the supported Linux amd64 and arm64 workloads.
//! Images cannot supply a profile. In particular, no namespace creation,
//! kernel module, mount, tracing, keyring, BPF or raw io_uring operations.
use serde_json::{Value, json};

const ALLOW: &str = "
    accept accept4 access alarm arch_prctl bind brk capget capset chdir chmod chown
    chroot clock_getres clock_gettime clock_nanosleep close close_range connect
    copy_file_range creat dup dup2 dup3 epoll_create epoll_create1 epoll_ctl
    epoll_pwait epoll_pwait2 epoll_wait eventfd eventfd2 execve execveat exit
    exit_group faccessat faccessat2 fadvise64 fallocate fchdir
    fchmod fchmodat fchmodat2 fchown fchownat fcntl fdatasync fgetxattr flistxattr
    flock fork fremovexattr fsetxattr fstat fstatfs fsync ftruncate futex futex_waitv
    futimesat get_mempolicy get_robust_list getcpu getcwd getdents getdents64
    getegid geteuid getgid getgroups getitimer getpeername getpgid getpgrp getpid
    getppid getpriority getrandom getresgid getresuid getrlimit getrusage getsid
    getsockname getsockopt gettid gettimeofday getuid getxattr inotify_add_watch
    inotify_init inotify_init1 inotify_rm_watch io_cancel io_destroy io_getevents
    io_pgetevents io_setup io_submit ioctl ioprio_get ioprio_set kill lchown
    lgetxattr link linkat listen listxattr llistxattr lremovexattr lseek lsetxattr
    lstat madvise membarrier memfd_create mincore mkdir mkdirat mlock mlock2
    mlockall mmap mprotect mq_getsetattr mq_notify mq_open mq_timedreceive
    mq_timedsend mq_unlink mremap msgctl msgget msgrcv msgsnd msync munlock
    munlockall munmap nanosleep newfstatat open openat openat2 pause pidfd_open
    pidfd_send_signal pipe pipe2 pkey_alloc pkey_free pkey_mprotect poll ppoll
    prctl pread64 preadv preadv2 prlimit64 pselect6 pwrite64 pwritev pwritev2
    read readahead readlink readlinkat readv recvfrom recvmmsg recvmsg
    removexattr rename renameat renameat2 restart_syscall rmdir rseq rt_sigaction
    rt_sigpending rt_sigprocmask rt_sigqueueinfo rt_sigreturn rt_sigsuspend
    rt_sigtimedwait rt_tgsigqueueinfo sched_get_priority_max sched_get_priority_min
    sched_getaffinity sched_getattr sched_getparam sched_getscheduler
    sched_rr_get_interval sched_setaffinity sched_setattr sched_setparam
    sched_setscheduler sched_yield seccomp select semctl semget semop semtimedop
    sendfile sendmmsg sendmsg sendto set_robust_list set_tid_address setfsgid
    setfsuid setgid setgroups setitimer setpgid setpriority setregid setresgid
    setresuid setreuid setrlimit setsid setsockopt setuid setxattr shmat shmctl
    shmdt shmget shutdown sigaltstack signalfd signalfd4 splice
    stat statfs statx symlink symlinkat sync sync_file_range syncfs sysinfo tee
    tgkill time timer_create timer_delete timer_getoverrun timer_gettime
    timer_settime timerfd_create timerfd_gettime timerfd_settime times tkill
    truncate umask uname unlink unlinkat utime utimensat utimes vfork vmsplice
    wait4 waitid write writev
";

pub(super) fn profile() -> Value {
    // clone3's flags live behind a pointer. ENOSYS requests libc's clone
    // fallback, where seccomp can inspect the flags directly.
    const NAMESPACE_FLAGS: i32 = libc::CLONE_NEWNS
        | libc::CLONE_NEWCGROUP
        | libc::CLONE_NEWUTS
        | libc::CLONE_NEWIPC
        | libc::CLONE_NEWUSER
        | libc::CLONE_NEWPID
        | libc::CLONE_NEWNET;
    let mut rules = vec![
        json!({"names":ALLOW.split_ascii_whitespace().collect::<Vec<_>>(),"action":"SCMP_ACT_ALLOW"}),
        json!({"names":["clone3"],"action":"SCMP_ACT_ERRNO","errnoRet":libc::ENOSYS}),
        json!({"names":["clone"],"action":"SCMP_ACT_ALLOW","args":[
            {"index":0,"value":NAMESPACE_FLAGS,"valueTwo":0,"op":"SCMP_CMP_MASKED_EQ"}
        ]}),
    ];
    // The network namespace isolates IP and abstract Unix sockets. Do not
    // expose other kernel protocol families such as VSOCK, PACKET or ALG.
    for family in [
        libc::AF_UNIX,
        libc::AF_INET,
        libc::AF_INET6,
        libc::AF_NETLINK,
    ] {
        rules.push(
            json!({"names":["socket","socketpair"],"action":"SCMP_ACT_ALLOW","args":[
                {"index":0,"value":family,"op":"SCMP_CMP_EQ"}
            ]}),
        );
    }
    // Support mkfifo without permitting device node creation.
    for (name, index) in [("mknod", 1), ("mknodat", 2)] {
        rules.push(json!({"names":[name],"action":"SCMP_ACT_ALLOW","args":[
            {"index":index,"value":libc::S_IFMT,"valueTwo":libc::S_IFIFO,"op":"SCMP_CMP_MASKED_EQ"}
        ]}));
    }
    json!({
        "defaultAction":"SCMP_ACT_ERRNO","defaultErrnoRet":libc::EPERM,
        "syscalls":rules
    })
}
