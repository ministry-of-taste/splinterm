//! The worker is single-threaded and has not yet read a byte of user code.

use std::io;

use anyhow::{Result, ensure};
use rustix::{
    fs::{FileType, fstat},
    process::{Resource, Rlimit, setrlimit},
};
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, apply_filter,
};

fn first_argument(value: u64) -> Result<SeccompRule> {
    Ok(SeccompRule::new(vec![SeccompCondition::new(
        0,
        SeccompCmpArgLen::Dword,
        SeccompCmpOp::Eq,
        value,
    )?])?)
}

fn filter() -> Result<BpfProgram> {
    let allowed = [
        libc::SYS_brk,
        libc::SYS_mmap,
        libc::SYS_mprotect,
        libc::SYS_munmap,
        libc::SYS_mremap,
        libc::SYS_madvise,
        libc::SYS_futex,
        libc::SYS_clock_gettime,
        // QuickJS seeds each runtime directly from the kernel.
        libc::SYS_getrandom,
        libc::SYS_rt_sigreturn,
        libc::SYS_exit,
        libc::SYS_exit_group,
    ];
    let mut rules = std::collections::BTreeMap::from([
        (libc::SYS_read, vec![first_argument(0)?]),
        (libc::SYS_write, vec![first_argument(1)?]),
        // Rust's stack-overflow handler restores the default disposition
        // before re-raising a fault. Denying this can loop on the same fault.
        (
            libc::SYS_rt_sigaction,
            vec![
                first_argument(u64::from(libc::SIGSEGV.unsigned_abs()))?,
                first_argument(u64::from(libc::SIGBUS.unsigned_abs()))?,
            ],
        ),
    ]);
    rules.extend(allowed.map(|syscall| (syscall, Vec::new())));
    let filter = SeccompFilter::new(
        rules,
        SeccompAction::Errno(libc::EPERM.unsigned_abs()),
        SeccompAction::Allow,
        std::env::consts::ARCH.try_into()?,
    )?;
    Ok(filter.try_into()?)
}

pub(super) fn enter() -> Result<()> {
    rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL))?;
    splinterm_inherited_fd::require_stdio_only()?;
    ensure!(std::env::vars_os().next().is_none());
    for stat in [fstat(io::stdin())?, fstat(io::stdout())?] {
        ensure!(FileType::from_raw_mode(stat.st_mode) == FileType::Fifo);
    }
    let policy = filter()?;
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)?;
    rustix::thread::set_no_new_privs(true)?;
    for (resource, limit) in [
        (Resource::As, 64 * 1024 * 1024),
        (Resource::Cpu, 51),
        (Resource::Nofile, 3),
        (Resource::Core, 0),
    ] {
        setrlimit(
            resource,
            Rlimit {
                current: Some(limit),
                maximum: Some(limit),
            },
        )?;
    }
    apply_filter(&policy)?;
    #[cfg(feature = "integration-test")]
    {
        // Probe the actual worker. The fd limit alone would return EMFILE.
        let file = std::fs::File::open("/dev/null").err();
        let pair = std::os::unix::net::UnixStream::pair().err();
        for error in [file, pair] {
            ensure!(error.and_then(|error| error.raw_os_error()) == Some(libc::EPERM));
        }
    }
    Ok(())
}
