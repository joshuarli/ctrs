//! Runs ctrs's Linux guest: in a VM with Apple's Virtualization.framework on
//! macOS, and as a plain root process beside the daemon on Linux, where the
//! host's own kernel runs the containers. Both give the daemon the same
//! types: a guest that dials in, and ports to connect to or listen on.

#[cfg(not(any(all(target_os = "macos", target_arch = "aarch64"), all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))))]
compile_error!("ctrs supports macOS on Apple silicon (aarch64-apple-darwin) and Linux on x86_64 and aarch64");

#[cfg(all(target_os = "macos", not(feature = "xvmm-trial")))]
mod apple;
#[cfg(all(target_os = "macos", not(feature = "xvmm-trial")))]
pub use apple::*;

#[cfg(any(target_os = "linux", feature = "xvmm-trial"))]
mod process;
#[cfg(any(target_os = "linux", feature = "xvmm-trial"))]
pub use process::*;
