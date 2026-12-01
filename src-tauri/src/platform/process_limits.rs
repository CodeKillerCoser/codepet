//! Process open-file-descriptor limit management behind a uniform interface.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenFileLimitAdjustment {
    pub previous_soft: u64,
    pub new_soft: u64,
    pub hard: u64,
}

/// Ensures the process soft open-file limit has adequate headroom for GUI,
/// provider subprocesses, SQLite, HTTP, and parallel WebRTC negotiation.
/// Returns `Ok(Some(_))` when raised, `Ok(None)` when already sufficient or
/// not applicable on the current platform.
pub fn ensure_open_file_limit() -> Result<Option<OpenFileLimitAdjustment>, String> {
    #[cfg(unix)]
    {
        unix_impl::ensure_open_file_limit(4096)
    }
    #[cfg(not(unix))]
    {
        Ok(None)
    }
}

#[cfg(unix)]
mod unix_impl {
    use super::OpenFileLimitAdjustment;

    // On macOS, launchctl GUI processes default to a soft RLIMIT_NOFILE of 256,
    // while rlim_max may be RLIM_INFINITY (which setrlimit rejects unless capped
    // to OPEN_MAX = 10240).
    #[cfg(target_os = "macos")]
    const HARD_CAP: u64 = 10_240;

    #[cfg(not(target_os = "macos"))]
    const HARD_CAP: u64 = 65_536;

    pub(super) fn compute_target_soft(current_soft: u64, hard: u64, desired: u64) -> Option<u64> {
        let ceiling = if hard == libc::RLIM_INFINITY as u64 {
            HARD_CAP
        } else {
            hard.min(HARD_CAP)
        };
        let target = desired.min(ceiling);
        if target > current_soft {
            Some(target)
        } else {
            None
        }
    }

    pub(super) fn ensure_open_file_limit(
        desired: u64,
    ) -> Result<Option<OpenFileLimitAdjustment>, String> {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` is a valid mutable rlimit struct passed to POSIX getrlimit.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
            return Err(format!(
                "getrlimit(RLIMIT_NOFILE) failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let previous_soft = limit.rlim_cur as u64;
        let hard = limit.rlim_max as u64;
        let Some(new_soft) = compute_target_soft(previous_soft, hard, desired) else {
            return Ok(None);
        };

        let updated = libc::rlimit {
            rlim_cur: new_soft as libc::rlim_t,
            rlim_max: limit.rlim_max,
        };
        // SAFETY: `updated` is a valid rlimit struct with rlim_cur <= rlim_max.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &updated) } != 0 {
            return Err(format!(
                "setrlimit(RLIMIT_NOFILE, soft={new_soft}) failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        Ok(Some(OpenFileLimitAdjustment {
            previous_soft,
            new_soft,
            hard,
        }))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn raises_low_soft_limit_up_to_desired_or_hard_ceiling() {
            assert_eq!(
                compute_target_soft(256, libc::RLIM_INFINITY as u64, 4096),
                Some(4096)
            );
            assert_eq!(compute_target_soft(256, 1024, 4096), Some(1024));
            assert_eq!(compute_target_soft(4096, 10240, 4096), None);
            assert_eq!(compute_target_soft(8192, 10240, 4096), None);
        }
    }
}
