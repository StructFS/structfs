//! Featherweight: a strawman Isotope runtime.
//!
//! Blocks are pico-processes whose entire world is StructFS reads and
//! writes; assemblies compose them with capability wiring. See
//! `featherweight-runtime` for the runtime library and the `fw` binary
//! for the CLI (`fw shell`, `fw run <assembly>`).
//!
//! This crate's library holds what the CLI grants beyond the runtime: the
//! [`network`] it provides as the `$net` import, and the process setup
//! the CLI does for it ([`raise_open_file_limit`]).

pub mod network;

/// The most open files a macOS process may ask for (`OPEN_MAX`), where the
/// hard limit reads unlimited but `setrlimit` refuses more.
#[cfg(target_os = "macos")]
const MACOS_OPEN_MAX: u64 = 10240;

/// Raise this process's soft limit on open files to its hard limit (on
/// macOS at most `OPEN_MAX`, 10240), never lowering it; the soft limit
/// in effect afterwards, or `None` where there is no such limit.
///
/// Every connection a block's network grant carries is a host socket, and
/// a shell's default soft limit is low (256 on macOS), so a block serving
/// a few dozen clients would otherwise fail with "too many open files".
/// `fw` calls this at startup, as servers commonly do; the hard limit,
/// which only a privileged process may raise, stays the operator's bound.
/// An embedder of the runtime library decides for its own process.
// `rlim_t` is `u64` here but not on every unix: the casts are portable.
#[allow(clippy::unnecessary_cast)]
pub fn raise_open_file_limit() -> Option<u64> {
    #[cfg(unix)]
    {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: getrlimit/setrlimit with a valid rlimit for the call.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
            return None;
        }
        let current = limit.rlim_cur as u64;
        #[allow(unused_mut)]
        let mut target = limit.rlim_max as u64;
        #[cfg(target_os = "macos")]
        {
            target = target.min(MACOS_OPEN_MAX);
        }
        if target > current {
            let raised = libc::rlimit {
                rlim_cur: target as libc::rlim_t,
                rlim_max: limit.rlim_max,
            };
            // SAFETY: as above.
            if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } == 0 {
                return Some(target);
            }
        }
        Some(current)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::raise_open_file_limit;

    #[test]
    #[allow(clippy::unnecessary_cast)]
    fn the_open_file_limit_is_raised_never_lowered() {
        let mut before = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: a valid rlimit for the call.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut before) },
            0
        );
        let raised = raise_open_file_limit().expect("unix has the limit");
        assert!(raised >= before.rlim_cur as u64);
        assert!(raised <= before.rlim_max as u64);
        // Idempotent: a second call keeps it.
        assert_eq!(raise_open_file_limit(), Some(raised));
    }
}
