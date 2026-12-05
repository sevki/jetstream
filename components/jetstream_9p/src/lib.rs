#![doc(
    html_logo_url = "https://raw.githubusercontent.com/sevki/jetstream/main/logo/JetStream.png"
)]
#![doc(
    html_favicon_url = "https://raw.githubusercontent.com/sevki/jetstream/main/logo/JetStream.png"
)]
#![cfg_attr(docsrs, feature(doc_cfg))]
// Copyright (c) 2024, Sevki <s@sevki.io>
// Copyright 2018 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
//! Two halves, split by feature:
//!
//! * `alloc` (default, implied by `std`): the 9P2000 protocol core in
//!   [`core`] — message types, framing, version negotiation and
//!   session state, with caller-owned buffers, no `std`, no
//!   `jetstream_rpc`, no `jetstream_libc`. This is what a bare-metal
//!   client (r9) vendors. The core speaks **9P2000 only**; see
//!   [`core`]'s docs for the dialect decision.
//! * `std` (default): the 9P2000.L message set (`messages`), the
//!   async `NineP200L` trait (`ninep_2000_l`) and the `jetstream_rpc`
//!   server (`server`). These need `std`, `jetstream_rpc` and
//!   `jetstream_libc`, and stay out of the kernel path.
#![cfg_attr(not(feature = "std"), no_std)]

// The core uses `alloc` types (`String`, `Vec`, `Data`) in both
// modes; `alloc::string::String` is the same type as
// `std::string::String`, so this is unconditional.
extern crate alloc;

/// The 9P2000 protocol core. Always present when `alloc` is on (which
/// `std` implies). No `std`, no `jetstream_rpc`, no `jetstream_libc`.
#[cfg(feature = "alloc")]
pub mod core;

// The 9P2000.L message set, the async trait and the rpc server: `std` only.
#[cfg(feature = "std")]
pub mod messages;
#[cfg(feature = "std")]
pub mod ninep_2000_l;
#[cfg(feature = "std")]
pub mod server;

// The protocol constants live in the core (defined once); the `std`
// half re-exports them so `crate::P9_QTDIR` keeps working.
#[cfg(feature = "alloc")]
pub use core::{
    DEFAULT_MSIZE, MAX_MESSAGE_SIZE, MIN_MESSAGE_SIZE, P9_QTAPPEND, P9_QTAUTH,
    P9_QTDIR, P9_QTEXCL, P9_QTFILE, P9_QTLINK, P9_QTMOUNT, P9_QTSYMLINK,
    P9_QTTMP,
};
#[cfg(feature = "std")]
use std::io;

#[cfg(feature = "std")]
use jetstream_libc as libc;

#[cfg(feature = "std")]
pub use self::messages::*;

#[cfg(feature = "std")]
pub fn error_to_rmessage(err: &io::Error) -> Rlerror {
    let errno = if let Some(errno) = err.raw_os_error() {
        errno
    } else {
        // Make a best-effort guess based on the kind.
        match err.kind() {
            io::ErrorKind::NotFound => libc::ENOENT,
            io::ErrorKind::PermissionDenied => libc::EPERM,
            io::ErrorKind::ConnectionRefused => libc::ECONNREFUSED,
            io::ErrorKind::ConnectionReset => libc::ECONNRESET,
            io::ErrorKind::ConnectionAborted => libc::ECONNABORTED,
            io::ErrorKind::NotConnected => libc::ENOTCONN,
            io::ErrorKind::AddrInUse => libc::EADDRINUSE,
            io::ErrorKind::AddrNotAvailable => libc::EADDRNOTAVAIL,
            io::ErrorKind::BrokenPipe => libc::EPIPE,
            io::ErrorKind::AlreadyExists => libc::EEXIST,
            io::ErrorKind::WouldBlock => libc::EWOULDBLOCK,
            io::ErrorKind::InvalidInput => libc::EINVAL,
            io::ErrorKind::InvalidData => libc::EINVAL,
            io::ErrorKind::TimedOut => libc::ETIMEDOUT,
            io::ErrorKind::WriteZero => libc::EIO,
            io::ErrorKind::Interrupted => libc::EINTR,
            io::ErrorKind::Other => libc::EIO,
            io::ErrorKind::UnexpectedEof => libc::EIO,
            _ => libc::EIO,
        }
    };

    Rlerror {
        ecode: errno as u32,
    }
}

// The rest of this file is the 9P2000.L / libc half: `std` only.
// The qid type constants and the message size constants live in the
// core and are re-exported above, so they are defined exactly once.

// Tlopen and Tlcreate flags.  Taken from "include/net/9p/9p.h" in the linux tree.
#[cfg(feature = "std")]
pub const P9_RDONLY: u32 = 0o00000000;
#[cfg(feature = "std")]
pub const P9_WRONLY: u32 = 0o00000001;
#[cfg(feature = "std")]
pub const P9_RDWR: u32 = 0o00000002;
#[cfg(feature = "std")]
pub const P9_NOACCESS: u32 = 0o00000003;
#[cfg(feature = "std")]
pub const P9_CREATE: u32 = 0o00000100;
#[cfg(feature = "std")]
pub const P9_EXCL: u32 = 0o00000200;
#[cfg(feature = "std")]
pub const P9_NOCTTY: u32 = 0o00000400;
#[cfg(feature = "std")]
pub const P9_TRUNC: u32 = 0o00001000;
#[cfg(feature = "std")]
pub const P9_APPEND: u32 = 0o00002000;
#[cfg(feature = "std")]
pub const P9_NONBLOCK: u32 = 0o00004000;
#[cfg(feature = "std")]
pub const P9_DSYNC: u32 = 0o00010000;
#[cfg(feature = "std")]
pub const P9_FASYNC: u32 = 0o00020000;
#[cfg(feature = "std")]
pub const P9_DIRECT: u32 = 0o00040000;
#[cfg(feature = "std")]
pub const P9_LARGEFILE: u32 = 0o00100000;
#[cfg(feature = "std")]
pub const P9_DIRECTORY: u32 = 0o00200000;
#[cfg(feature = "std")]
pub const P9_NOFOLLOW: u32 = 0o00400000;
#[cfg(feature = "std")]
pub const P9_NOATIME: u32 = 0o01000000;
#[cfg(feature = "std")]
pub const _P9_CLOEXEC: u32 = 0o02000000;
#[cfg(feature = "std")]
pub const P9_SYNC: u32 = 0o04000000;

// Mapping from 9P flags to libc flags.
#[cfg(feature = "std")]
pub const MAPPED_FLAGS: [(u32, i32); 16] = [
    (P9_WRONLY, libc::O_WRONLY),
    (P9_RDWR, libc::O_RDWR),
    (P9_CREATE, libc::O_CREAT),
    (P9_EXCL, libc::O_EXCL),
    (P9_NOCTTY, libc::O_NOCTTY),
    (P9_TRUNC, libc::O_TRUNC),
    (P9_APPEND, libc::O_APPEND),
    (P9_NONBLOCK, libc::O_NONBLOCK),
    (P9_DSYNC, libc::O_DSYNC),
    (P9_FASYNC, 0), // Unsupported
    (P9_DIRECT, libc::O_DIRECT),
    (P9_LARGEFILE, libc::O_LARGEFILE),
    (P9_DIRECTORY, libc::O_DIRECTORY),
    (P9_NOFOLLOW, libc::O_NOFOLLOW),
    (P9_NOATIME, libc::O_NOATIME),
    (P9_SYNC, libc::O_SYNC),
];

// Bitmask values for the getattr request.
#[cfg(feature = "std")]
pub const _P9_GETATTR_MODE: u64 = 0x00000001;
#[cfg(feature = "std")]
pub const _P9_GETATTR_NLINK: u64 = 0x00000002;
#[cfg(feature = "std")]
pub const _P9_GETATTR_UID: u64 = 0x00000004;
#[cfg(feature = "std")]
pub const _P9_GETATTR_GID: u64 = 0x00000008;
#[cfg(feature = "std")]
pub const _P9_GETATTR_RDEV: u64 = 0x00000010;
#[cfg(feature = "std")]
pub const _P9_GETATTR_ATIME: u64 = 0x00000020;
#[cfg(feature = "std")]
pub const _P9_GETATTR_MTIME: u64 = 0x00000040;
#[cfg(feature = "std")]
pub const _P9_GETATTR_CTIME: u64 = 0x00000080;
#[cfg(feature = "std")]
pub const _P9_GETATTR_INO: u64 = 0x00000100;
#[cfg(feature = "std")]
pub const _P9_GETATTR_SIZE: u64 = 0x00000200;
#[cfg(feature = "std")]
pub const _P9_GETATTR_BLOCKS: u64 = 0x00000400;

#[cfg(feature = "std")]
pub const _P9_GETATTR_BTIME: u64 = 0x00000800;
#[cfg(feature = "std")]
pub const _P9_GETATTR_GEN: u64 = 0x00001000;
#[cfg(feature = "std")]
pub const _P9_GETATTR_DATA_VERSION: u64 = 0x00002000;

#[cfg(feature = "std")]
pub const P9_GETATTR_BASIC: u64 = 0x000007ff; // Mask for fields up to BLOCKS
#[cfg(feature = "std")]
pub const _P9_GETATTR_ALL: u64 = 0x00003fff; // Mask for All fields above

// Bitmask values for the setattr request.
#[cfg(feature = "std")]
pub const P9_SETATTR_MODE: u32 = 0x00000001;
#[cfg(feature = "std")]
pub const P9_SETATTR_UID: u32 = 0x00000002;
#[cfg(feature = "std")]
pub const P9_SETATTR_GID: u32 = 0x00000004;
#[cfg(feature = "std")]
pub const P9_SETATTR_SIZE: u32 = 0x00000008;
#[cfg(feature = "std")]
pub const P9_SETATTR_ATIME: u32 = 0x00000010;
#[cfg(feature = "std")]
pub const P9_SETATTR_MTIME: u32 = 0x00000020;
#[cfg(feature = "std")]
pub const P9_SETATTR_CTIME: u32 = 0x00000040;
#[cfg(feature = "std")]
pub const P9_SETATTR_ATIME_SET: u32 = 0x00000080;
#[cfg(feature = "std")]
pub const P9_SETATTR_MTIME_SET: u32 = 0x00000100;

// 9p lock constants. Taken from "include/net/9p/9p.h" in the linux kernel.
#[cfg(feature = "std")]
pub const _P9_LOCK_TYPE_RDLCK: u8 = 0;
#[cfg(feature = "std")]
pub const _P9_LOCK_TYPE_WRLCK: u8 = 1;
#[cfg(feature = "std")]
pub const P9_LOCK_TYPE_UNLCK: u8 = 2;
#[cfg(feature = "std")]
pub const _P9_LOCK_FLAGS_BLOCK: u8 = 1;
#[cfg(feature = "std")]
pub const _P9_LOCK_FLAGS_RECLAIM: u8 = 2;
#[cfg(feature = "std")]
pub const P9_LOCK_SUCCESS: u8 = 0;
#[cfg(feature = "std")]
pub const _P9_LOCK_BLOCKED: u8 = 1;
#[cfg(feature = "std")]
pub const _P9_LOCK_ERROR: u8 = 2;
#[cfg(feature = "std")]
pub const _P9_LOCK_GRACE: u8 = 3;
