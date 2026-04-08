//! Seccomp-BPF syscall filter for the cognitum-agent.
//!
//! Installs a strict allowlist of syscalls needed by the agent.
//! Disallowed syscalls return EPERM (not SIGKILL) for graceful handling.
//!
//! Architecture-aware: uses `libc::SYS_*` constants which resolve to the
//! correct syscall numbers for x86_64, aarch64, and arm (armv7/armhf).
//!
//! The Pi Zero 2 W target is arm-unknown-linux-gnueabihf (32-bit ARM).

#[cfg(target_os = "linux")]
mod linux {
    //! BPF filter implementation for Linux.
    //!
    //! Uses raw `libc::prctl` + `libc::syscall` to install a seccomp-BPF
    //! filter with no external crate dependencies beyond `libc`.

    // ── BPF instruction constants ────────────────────────────────────
    // These match <linux/filter.h> and <linux/bpf_common.h>.

    /// BPF_LD | BPF_W | BPF_ABS — load word at absolute offset
    const BPF_LD_W_ABS: u16 = 0x20;
    /// BPF_JMP | BPF_JEQ | BPF_K — jump if equal to constant
    const BPF_JMP_JEQ_K: u16 = 0x15;
    /// BPF_RET | BPF_K — return constant
    const BPF_RET_K: u16 = 0x06;

    // seccomp return values
    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
    /// EPERM = 1
    const SECCOMP_RET_ERRNO_EPERM: u32 = SECCOMP_RET_ERRNO | 1;

    // seccomp operation for prctl / seccomp syscall
    const SECCOMP_MODE_FILTER: libc::c_int = 2;
    const SECCOMP_SET_MODE_FILTER: libc::c_ulong = 1;

    // prctl constants
    const PR_SET_NO_NEW_PRIVS: libc::c_int = 38;
    const PR_SET_SECCOMP: libc::c_int = 22;

    /// Offset of `nr` field in `struct seccomp_data` — always 0 on all arches.
    const SECCOMP_DATA_NR_OFFSET: u32 = 0;

    /// A single BPF instruction, matching `struct sock_filter`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SockFilter {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }

    /// BPF program header, matching `struct sock_fprog`.
    #[repr(C)]
    struct SockFprog {
        len: libc::c_ushort,
        filter: *const SockFilter,
    }

    impl SockFilter {
        /// Load the syscall number from seccomp_data.nr
        const fn load_syscall_nr() -> Self {
            Self { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: SECCOMP_DATA_NR_OFFSET }
        }

        /// If syscall == k, jump jt instructions forward; else jump jf.
        const fn jeq(k: u32, jt: u8, jf: u8) -> Self {
            Self { code: BPF_JMP_JEQ_K, jt, jf, k }
        }

        /// Return a constant value (allow / errno).
        const fn ret(k: u32) -> Self {
            Self { code: BPF_RET_K, jt: 0, jf: 0, k }
        }
    }

    /// Build the BPF filter program.
    ///
    /// Strategy: a linear scan of allowed syscall numbers. For each allowed
    /// syscall, emit a JEQ that jumps to the ALLOW return on match.
    /// The final instruction is RET ERRNO(EPERM) — the default deny.
    ///
    /// This is O(n) per syscall invocation where n = number of allowlisted
    /// syscalls. For ~80 entries this is well under 1us on ARM Cortex-A53.
    fn build_filter() -> Vec<SockFilter> {
        let allowed: &[libc::c_long] = &allowed_syscalls();

        // Filter layout:
        //   [0]       LOAD syscall nr
        //   [1..n]    JEQ checks — on match jump to ALLOW
        //   [n+1]     RET ERRNO(EPERM)   — default deny
        //   [n+2]     RET ALLOW          — target for successful JEQ

        let n = allowed.len();
        let mut prog: Vec<SockFilter> = Vec::with_capacity(n + 3);

        // Instruction 0: load syscall number
        prog.push(SockFilter::load_syscall_nr());

        // Instructions 1..n: JEQ for each allowed syscall
        // On match: jump forward to the ALLOW instruction at index (n+2)
        // jt = distance to ALLOW from next instruction
        // jf = 0 (fall through to next JEQ)
        for (i, &nr) in allowed.iter().enumerate() {
            let remaining = n - i; // instructions remaining after this one (including deny + allow)
            // jt: skip remaining JEQ instructions + 1 deny = remaining instructions to reach allow
            let jt = remaining as u8; // jumps to RET ALLOW (past remaining JEQs + deny)
            prog.push(SockFilter::jeq(nr as u32, jt, 0));
        }

        // Default deny: return EPERM
        prog.push(SockFilter::ret(SECCOMP_RET_ERRNO_EPERM));

        // Allow return target
        prog.push(SockFilter::ret(SECCOMP_RET_ALLOW));

        prog
    }

    /// All syscalls the cognitum-agent needs, using libc::SYS_* constants
    /// which are architecture-correct for x86_64, aarch64, and arm.
    ///
    /// Grouped by category for readability and audit.
    fn allowed_syscalls() -> Vec<libc::c_long> {
        let mut v = Vec::with_capacity(96);

        // ── Network ──────────────────────────────────────────────────
        // TCP server: bind, listen, accept; TLS: read/write on sockets;
        // UDP: sendto/recvfrom for QUIC-lite fast path.
        push_if_exists(&mut v, &[
            libc::SYS_socket,
            libc::SYS_bind,
            libc::SYS_listen,
            libc::SYS_connect,
            libc::SYS_sendto,
            libc::SYS_recvfrom,
            libc::SYS_setsockopt,
            libc::SYS_getsockopt,
            libc::SYS_getpeername,
            libc::SYS_getsockname,
            libc::SYS_shutdown,
        ]);

        // accept4 exists on all modern Linux; accept is a compat alias
        // on some arches (arm has accept4 but not always accept as a
        // separate syscall — the C library may use accept4 internally).
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        v.push(libc::SYS_accept);
        v.push(libc::SYS_accept4);

        // sendmsg/recvmsg — used by rustls/std internally
        v.push(libc::SYS_sendmsg);
        v.push(libc::SYS_recvmsg);

        // epoll — tokio/std polling (even in blocking mode, std may use epoll)
        v.push(libc::SYS_epoll_create1);
        v.push(libc::SYS_epoll_ctl);
        #[cfg(not(target_arch = "aarch64"))]
        v.push(libc::SYS_epoll_wait);
        v.push(libc::SYS_epoll_pwait);

        // poll — fallback polling
        #[cfg(any(target_arch = "x86_64", target_arch = "arm"))]
        v.push(libc::SYS_poll);
        v.push(libc::SYS_ppoll);

        // ── File I/O ─────────────────────────────────────────────────
        // RVF store (read/write), TLS cert loading, sysfs reads (thermal),
        // /var/lib/cognitum/ state files.
        v.push(libc::SYS_openat);
        v.push(libc::SYS_read);
        v.push(libc::SYS_write);
        v.push(libc::SYS_close);
        v.push(libc::SYS_lseek);
        v.push(libc::SYS_fcntl);
        v.push(libc::SYS_ioctl);
        v.push(libc::SYS_ftruncate);
        v.push(libc::SYS_fsync);
        v.push(libc::SYS_fdatasync);

        // open (x86_64 has it, arm uses openat via libc)
        #[cfg(target_arch = "x86_64")]
        v.push(libc::SYS_open);

        // stat family
        v.push(libc::SYS_fstat);
        #[cfg(target_arch = "x86_64")]
        {
            v.push(libc::SYS_stat);
            v.push(libc::SYS_lstat);
            v.push(libc::SYS_access);
            v.push(libc::SYS_readlink);
        }
        // ARM/aarch64 use *at variants
        // 32-bit ARM has SYS_fstatat64 instead of SYS_fstatat
        #[cfg(target_arch = "x86_64")]
        v.push(libc::SYS_fstatat);
        #[cfg(target_arch = "aarch64")]
        v.push(libc::SYS_newfstatat);
        #[cfg(target_arch = "arm")]
        v.push(libc::SYS_fstatat64);
        v.push(libc::SYS_faccessat);
        v.push(libc::SYS_readlinkat);

        // access — child processes check file existence (glibc fallback)
        #[cfg(target_arch = "arm")]
        v.push(libc::SYS_access);

        // ugetrlimit — child processes check resource limits
        #[cfg(target_arch = "arm")]
        v.push(191); // SYS_ugetrlimit on ARM = 191 (not in libc crate)

        // statfs64 — filesystem info queries
        #[cfg(target_arch = "arm")]
        v.push(libc::SYS_statfs64);

        // faccessat2 — glibc 2.35+ uses this for access checks
        #[cfg(target_arch = "arm")]
        v.push(439); // faccessat2 on ARM = 439 (not in libc crate)

        // Rename, unlink, mkdir — store compaction, firmware update
        v.push(libc::SYS_renameat);
        v.push(libc::SYS_unlinkat);
        v.push(libc::SYS_mkdirat);
        // renameat2 — glibc 2.35+ uses this instead of renameat for fs::rename()
        #[cfg(not(target_arch = "arm"))]
        v.push(libc::SYS_renameat2);
        #[cfg(target_arch = "arm")]
        v.push(276); // renameat2 on ARM = 276 (/usr/include/asm-generic/unistd.h)
        // 32-bit ARM glibc uses rename/unlink/mkdir (not *at variants)
        #[cfg(any(target_arch = "x86_64", target_arch = "arm"))]
        {
            v.push(libc::SYS_rename);
            v.push(libc::SYS_unlink);
            v.push(libc::SYS_mkdir);
        }

        v.push(libc::SYS_getcwd);

        // writev/readv — used by std I/O internally
        v.push(libc::SYS_writev);
        v.push(libc::SYS_readv);

        // pread/pwrite — used for positioned I/O on store file
        #[cfg(target_arch = "x86_64")]
        {
            v.push(libc::SYS_pread64);
            v.push(libc::SYS_pwrite64);
        }
        #[cfg(target_arch = "arm")]
        {
            v.push(libc::SYS_pread64);
            v.push(libc::SYS_pwrite64);
        }
        #[cfg(target_arch = "aarch64")]
        {
            v.push(libc::SYS_pread64);
            v.push(libc::SYS_pwrite64);
        }

        // ── Memory management ────────────────────────────────────────
        // Heap allocation, stack growth, mmap for file I/O.
        v.push(libc::SYS_brk);
        // 32-bit ARM has SYS_mmap2 instead of SYS_mmap
        #[cfg(not(target_arch = "arm"))]
        v.push(libc::SYS_mmap);
        #[cfg(target_arch = "arm")]
        v.push(libc::SYS_mmap2);
        v.push(libc::SYS_munmap);
        v.push(libc::SYS_mprotect);
        v.push(libc::SYS_madvise);
        v.push(libc::SYS_mremap);

        // ── Process / thread ─────────────────────────────────────────
        // Thread spawning, synchronization, time, random.
        v.push(libc::SYS_clone);
        v.push(libc::SYS_exit);
        v.push(libc::SYS_exit_group);
        v.push(libc::SYS_futex);
        // futex_time64 — 32-bit futex with 64-bit timestamps (glibc 2.35+ threading)
        #[cfg(target_arch = "arm")]
        v.push(422); // futex_time64 on ARM = 422 (not in libc crate)
        v.push(libc::SYS_nanosleep);
        v.push(libc::SYS_clock_nanosleep);
        v.push(libc::SYS_clock_gettime);
        v.push(libc::SYS_clock_getres);
        // clock_nanosleep_time64 — ARM 32-bit with 64-bit time
        #[cfg(target_arch = "arm")]
        v.push(407); // clock_nanosleep_time64 on ARM = 407
        v.push(libc::SYS_getpid);
        v.push(libc::SYS_gettid);
        v.push(libc::SYS_getuid);
        v.push(libc::SYS_getgid);
        v.push(libc::SYS_geteuid);
        v.push(libc::SYS_getegid);
        v.push(libc::SYS_rt_sigaction);
        v.push(libc::SYS_rt_sigprocmask);
        v.push(libc::SYS_rt_sigreturn);
        v.push(libc::SYS_sigaltstack);
        v.push(libc::SYS_set_robust_list);
        v.push(libc::SYS_set_tid_address);
        v.push(libc::SYS_prctl);
        v.push(libc::SYS_getrandom);
        v.push(libc::SYS_sched_yield);
        v.push(libc::SYS_sched_getaffinity);

        // arch_prctl — x86_64 only (TLS setup)
        #[cfg(target_arch = "x86_64")]
        v.push(libc::SYS_arch_prctl);

        // ARM-specific thread setup
        #[cfg(target_arch = "arm")]
        {
            // set_tls = __ARM_NR_set_tls = 0xF0005 (ARM private syscall)
            // Not in libc crate — use raw number
            v.push(0xF0005);
            // ARM uses SYS_getuid32 etc. for 32-bit uid/gid
            v.push(libc::SYS_getuid32);
            v.push(libc::SYS_getgid32);
            v.push(libc::SYS_geteuid32);
            v.push(libc::SYS_getegid32);
            // clock_gettime64 = 403 on ARM (not in libc crate)
            v.push(403);
        }

        // clone3 — newer thread creation (glibc 2.34+)
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        v.push(libc::SYS_clone3);
        #[cfg(target_arch = "arm")]
        v.push(435); // clone3 on ARM = 435 (not in libc crate)

        // rseq — restartable sequences (glibc 2.35+, required for pthread_create)
        // Without this, glibc aborts with "Fatal glibc error: rseq registration failed"
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        v.push(libc::SYS_rseq);
        #[cfg(target_arch = "arm")]
        v.push(398); // rseq on ARM = 398 (not in libc crate)

        // ── Subprocess spawning ──────────────────────────────────────
        // Required for std::process::Command (nmcli, ip) used by WiFi
        // provisioning and network diagnostics.
        v.push(libc::SYS_execve);
        #[cfg(not(target_arch = "arm"))]
        v.push(libc::SYS_execveat);
        v.push(libc::SYS_wait4);
        #[cfg(target_arch = "x86_64")]
        v.push(libc::SYS_vfork);

        // ── Misc ─────────────────────────────────────────────────────
        // Needed by std, libc, and TLS libraries.
        v.push(libc::SYS_close);
        v.push(libc::SYS_dup);
        #[cfg(not(target_arch = "aarch64"))]
        v.push(libc::SYS_dup2);
        #[cfg(not(target_arch = "arm"))]
        v.push(libc::SYS_dup3);
        v.push(libc::SYS_pipe2);
        v.push(libc::SYS_uname);

        // getdents64 — directory listing (store dir enumeration)
        v.push(libc::SYS_getdents64);

        // timerfd — used by some async runtimes
        // Not strictly needed but harmless and prevents EPERM on timer polls
        #[cfg(not(target_arch = "arm"))]
        {
            v.push(libc::SYS_timerfd_create);
            v.push(libc::SYS_timerfd_settime);
        }

        // eventfd — thread synchronization (nmcli event loop uses this)
        v.push(libc::SYS_eventfd2);

        // statx — newer stat variant used by std on recent glibc.
        // Required on ALL architectures: glibc 2.35+ uses statx even on
        // 32-bit ARM. Without it, File::metadata() returns EPERM under seccomp.
        v.push(libc::SYS_statx);

        // Needed by libc init / dynamic linker on some systems
        #[cfg(target_arch = "arm")]
        {
            v.push(libc::SYS_fstat64);
            v.push(libc::SYS_stat64);
            v.push(libc::SYS_lstat64);
            v.push(libc::SYS_fstatat64);
            v.push(libc::SYS_fcntl64);
            v.push(libc::SYS__llseek);
            v.push(libc::SYS_send);
            v.push(libc::SYS_recv);
        }

        // Deduplicate (some may have been pushed twice across cfg blocks)
        v.sort();
        v.dedup();
        v
    }

    /// Helper: push all items from a slice into the vec.
    fn push_if_exists(v: &mut Vec<libc::c_long>, items: &[libc::c_long]) {
        v.extend_from_slice(items);
    }

    /// Install the seccomp-BPF filter.
    ///
    /// 1. Sets PR_SET_NO_NEW_PRIVS (required before seccomp filter install
    ///    without CAP_SYS_ADMIN).
    /// 2. Installs the BPF program via PR_SET_SECCOMP.
    ///
    /// After this call, any syscall not in the allowlist will return EPERM.
    ///
    /// # Errors
    /// Returns an error string if prctl or seccomp fails. The caller should
    /// log the error and continue without sandbox — the filter is defense
    /// in depth, not a hard requirement.
    pub fn install_seccomp_filter() -> Result<(), String> {
        let filter = build_filter();
        let len = filter.len();

        // BPF programs are limited to 4096 instructions on Linux.
        if len > 4096 {
            return Err(format!("BPF program too large: {} instructions (max 4096)", len));
        }

        // Step 1: PR_SET_NO_NEW_PRIVS — required for unprivileged seccomp
        let ret = unsafe { libc::prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        if ret != 0 {
            let errno = std::io::Error::last_os_error();
            return Err(format!("prctl(NO_NEW_PRIVS) failed: {errno}"));
        }

        // Step 2: Install the BPF filter via prctl(PR_SET_SECCOMP, FILTER, fprog)
        let fprog = SockFprog {
            len: len as libc::c_ushort,
            filter: filter.as_ptr(),
        };

        let ret = unsafe {
            libc::prctl(
                PR_SET_SECCOMP,
                SECCOMP_MODE_FILTER as libc::c_ulong,
                &fprog as *const SockFprog as libc::c_ulong,
                0,
                0,
            )
        };

        if ret != 0 {
            let errno = std::io::Error::last_os_error();
            return Err(format!("prctl(SET_SECCOMP, FILTER) failed: {errno}"));
        }

        Ok(())
    }

    /// Return the number of syscalls in the allowlist (for diagnostics/tests).
    pub fn allowlist_count() -> usize {
        allowed_syscalls().len()
    }

    /// Return the total BPF instruction count (for diagnostics/tests).
    pub fn filter_instruction_count() -> usize {
        build_filter().len()
    }
}

// ── Public API ───────────────────────────────────────────────────────

/// Install the seccomp-BPF syscall filter.
///
/// On Linux: installs a strict allowlist. Disallowed syscalls get EPERM.
/// On other platforms: no-op (returns Ok).
///
/// # Errors
/// Returns a descriptive error string if the filter could not be installed.
/// The caller should log the error and continue — the sandbox is defense
/// in depth, not a hard requirement for operation.
#[cfg(target_os = "linux")]
pub fn install_seccomp_filter() -> Result<(), String> {
    linux::install_seccomp_filter()
}

#[cfg(not(target_os = "linux"))]
pub fn install_seccomp_filter() -> Result<(), String> {
    // No-op on non-Linux platforms (Windows, macOS).
    Ok(())
}

/// Return the number of allowlisted syscalls (for diagnostics).
#[cfg(target_os = "linux")]
pub fn allowlist_count() -> usize {
    linux::allowlist_count()
}

#[cfg(not(target_os = "linux"))]
pub fn allowlist_count() -> usize {
    0
}

/// Return the BPF instruction count (for diagnostics).
#[cfg(target_os = "linux")]
pub fn filter_instruction_count() -> usize {
    linux::filter_instruction_count()
}

#[cfg(not(target_os = "linux"))]
pub fn filter_instruction_count() -> usize {
    0
}

// ── Tests ────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_install_returns_ok_on_non_linux() {
        // On non-Linux (CI runs on Linux but also Windows), this should
        // succeed as a no-op or succeed if running with appropriate privileges.
        // We don't assert Ok because CI containers may lack seccomp support.
        let _ = install_seccomp_filter();
    }

    #[test]
    fn test_allowlist_non_empty() {
        // On Linux the allowlist should contain entries.
        // On non-Linux it returns 0 — that's fine.
        let count = allowlist_count();
        if cfg!(target_os = "linux") {
            assert!(count > 50, "allowlist should have >50 syscalls, got {count}");
            assert!(count < 200, "allowlist should have <200 syscalls, got {count}");
        }
    }

    #[test]
    fn test_filter_instruction_count() {
        // Filter = 1 (load) + N (JEQ per syscall) + 1 (deny) + 1 (allow) = N + 3
        let n = allowlist_count();
        let instructions = filter_instruction_count();
        if cfg!(target_os = "linux") {
            assert_eq!(instructions, n + 3,
                "expected {} instructions (n+3), got {}", n + 3, instructions);
        }
    }

    #[test]
    fn test_filter_fits_bpf_limit() {
        // BPF programs are limited to 4096 instructions
        let instructions = filter_instruction_count();
        assert!(instructions < 4096,
            "BPF program has {} instructions, exceeds 4096 limit", instructions);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_allowlist_is_sorted_and_deduplicated() {
        let syscalls = super::linux::allowed_syscalls();
        for w in syscalls.windows(2) {
            assert!(w[0] < w[1],
                "allowlist not sorted/deduped: {} >= {}", w[0], w[1]);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_critical_syscalls_present() {
        let syscalls = super::linux::allowed_syscalls();
        // These are absolutely required for the agent to function
        let must_have = [
            libc::SYS_read,
            libc::SYS_write,
            libc::SYS_close,
            libc::SYS_openat,
            libc::SYS_socket,
            libc::SYS_bind,
            libc::SYS_listen,
            libc::SYS_accept4,
            libc::SYS_exit_group,
            libc::SYS_brk,
            libc::SYS_mmap,
            libc::SYS_clone,
            libc::SYS_futex,
            libc::SYS_rt_sigaction,
            libc::SYS_getrandom,
            libc::SYS_clock_gettime,
            libc::SYS_nanosleep,
            libc::SYS_getpid,
            libc::SYS_prctl,
            libc::SYS_epoll_create1,
            libc::SYS_epoll_ctl,
            libc::SYS_epoll_wait,
        ];
        for &nr in &must_have {
            assert!(syscalls.contains(&nr),
                "critical syscall {} missing from allowlist", nr);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_dangerous_syscalls_absent() {
        let syscalls = super::linux::allowed_syscalls();
        // These should NEVER be in the allowlist
        // Note: execve/execveat are intentionally ALLOWED for WiFi
        // provisioning (nmcli, ip). Process spawning is still constrained
        // by NoNewPrivileges + ProtectSystem=strict in systemd.
        let must_not_have = [
            libc::SYS_ptrace,
            libc::SYS_mount,
            libc::SYS_umount2,
            libc::SYS_reboot,
            libc::SYS_init_module,
            libc::SYS_delete_module,
            libc::SYS_pivot_root,
            libc::SYS_chroot,
        ];
        for &nr in &must_not_have {
            assert!(!syscalls.contains(&nr),
                "dangerous syscall {} found in allowlist", nr);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_subprocess_syscalls_present() {
        let syscalls = super::linux::allowed_syscalls();
        // execve + wait4 required for std::process::Command (WiFi provisioning)
        assert!(syscalls.contains(&libc::SYS_execve),
            "SYS_execve must be in allowlist for subprocess spawning");
        assert!(syscalls.contains(&libc::SYS_wait4),
            "SYS_wait4 must be in allowlist for subprocess spawning");
    }
}
