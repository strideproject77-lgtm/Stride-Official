//! Linux kernel-object semantics for the Stride Android translation layer.
//!
//! This crate implements, as pure-Rust dependency-free building blocks, the
//! Linux/POSIX behaviors Android native libraries expect from the kernel:
//! futex wait/wake (futex(2)), eventfd(2), timerfd_create(2), epoll(7),
//! poll(2)/select(2) guest-layout helpers, BSD socket address marshalling,
//! synthetic /proc generators, and the Android system-property lookup
//! surface. Normative sources are the public Linux man-pages and Android
//! NDK headers only.
//!
//! Design rules:
//! - `std` only; no external crates; no `unsafe`.
//! - No global statics: one instance per runtime, owned by the integration
//!   layer (see docs/husk-audit/03-integration-map.md).
//! - Honest failure: anything not implemented returns the real errno, never
//!   a fake success.

pub mod epoll;
pub mod eventfd;
pub mod futex;
pub mod net;
pub mod poll;
pub mod procfs;
pub mod sysprops;
pub mod timerfd;
