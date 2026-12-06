//! Runs ctrs's Linux guest: in a VM with Apple's Virtualization.framework on
//! macOS, and as a plain root process beside the daemon on Linux, where the
//! host's own kernel runs the containers. Both give the daemon the same
//! types: a guest that dials in, and ports to connect to or listen on.

#[cfg(not(any(all(target_os = "macos", target_arch = "aarch64"), all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))))]
compile_error!("ctrs supports macOS on Apple silicon (aarch64-apple-darwin) and Linux on x86_64 and aarch64");

#[cfg(target_os = "macos")]
mod apple;
#[cfg(target_os = "macos")]
pub use apple::*;

#[cfg(target_os = "linux")]
mod process;
#[cfg(target_os = "linux")]
pub use process::*;
