// Copyright (c) 2024, Sevki <s@sevki.io>
// Copyright 2018 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
//! The 9P protocol core: message types, framing, version negotiation and
//! session state. No `std`, no `jetstream_rpc`, no `jetstream_libc`, no
//! Tokio, no QUIC. Needs only `core` + `alloc`.
//!
//! # Dialect
//!
//! This core speaks **9P2000 only**. It negotiates the version string
//! `"9P2000"` and does not accept `"9P2000.L"`. The 9P2000.L dialect
//! (`.L` operations such as `Tlopen`/`Tgetattr`/`Treaddir` and the
//! `Rlerror` numeric error reply) is a different protocol with
//! different messages, different error reporting and different
//! directory-read semantics; it is NOT substituted here, and it stays
//! in the `std` half of this crate (`messages.rs`, `ninep_2000_l.rs`,
//! `server.rs`) behind the `std` feature. A peer that offers only
//! `"9P2000.L"` gets an `Rerror` and the version negotiation fails
//! rather than silently speaking `.L`.
//!
//! # 9P2000 behaviour preserved
//!
//! * The classic message set: `Tversion`/`Rversion`, `Tauth`/`Rauth`,
//!   `Tattach`/`Rattach`, `Tflush`/`Rflush`, `Twalk`/`Rwalk`,
//!   `Topen`/`Ropen`, `Tcreate`/`Rcreate`, `Tread`/`Rread`,
//!   `Twrite`/`Rwrite`, `Tclunk`/`Rclunk`, `Tremove`/`Rremove`,
//!   `Tstat`/`Rstat`, `Twstat`/`Rwstat`, and `Rerror` (a string).
//!   There is no `Tlopen`, `Tgetattr`, `Treaddir` or `Rlerror` here.
//! * Errors are `Rerror` with a human-readable string (`ename`), not
//!   a numeric `ecode`.
//! * Directory reads are plain `Tread`s whose payload is a sequence
//!   of `Stat` entries; there is no `Treaddir`.
//! * `Topen`/`Tcreate` return an `iounit` (the server's maximum
//!   read/write unit); `.L`'s `Tlopen`/`Tlcreate` do not.
//!
//! # I/O identity
//!
//! Everything here is written against
//! [`jetstream_wireformat::io::{Read, Write}`]. With `std` those are
//! `std::io`; without `std` they are the minimal traits over `&[u8]`
//! and `&mut [u8]`. A transport implements those two traits and
//! nothing else. Buffers are always caller-owned: `encode_*` writes
//! into a `&mut [u8]` the caller provides and reports how many bytes
//! it wrote; `decode_*` reads from a `&[u8]` and reports how many
//! bytes it consumed. Nothing here allocates except the owned message
//! fields themselves (`String`, `Vec`, `Data`), which come from the
//! `alloc` crate.
use alloc::{string::String, vec::Vec};

use jetstream_macros::JetStreamWireFormat;
use jetstream_wireformat::{
    io::{self, ErrorKind, Read, Write},
    Data, WireFormat,
};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// The version string this core negotiates. 9P2000 only; see the module
/// docs. A peer offering anything else is refused.
pub const VERSION_9P2000: &str = "9P2000";

/// Minimum and maximum message size we expect from a peer.
pub const MIN_MESSAGE_SIZE: u32 = 256;
pub const MAX_MESSAGE_SIZE: u32 = 64 * 1024 + 24; // 64 KiB of payload plus some extra for the header

/// The msize we offer when we initiate version negotiation.
pub const DEFAULT_MSIZE: u32 = 8192;

// 9P2000 message type numbers. The protocol specifies each R* message
// to be the corresponding T* message plus one.
pub const TVERSION: u8 = 100;
pub const RVERSION: u8 = TVERSION + 1;
pub const TAUTH: u8 = 102;
pub const RAUTH: u8 = TAUTH + 1;
pub const TATTACH: u8 = 104;
pub const RATTACH: u8 = TATTACH + 1;
pub const TERROR: u8 = 106;
pub const RERROR: u8 = TERROR + 1;
pub const TFLUSH: u8 = 108;
pub const RFLUSH: u8 = TFLUSH + 1;
pub const TWALK: u8 = 110;
pub const RWALK: u8 = TWALK + 1;
pub const TOPEN: u8 = 112;
pub const ROPEN: u8 = TOPEN + 1;
pub const TCREATE: u8 = 114;
pub const RCREATE: u8 = TCREATE + 1;
pub const TREAD: u8 = 116;
pub const RREAD: u8 = TREAD + 1;
pub const TWRITE: u8 = 118;
pub const RWRITE: u8 = TWRITE + 1;
pub const TCLUNK: u8 = 120;
pub const RCLUNK: u8 = TCLUNK + 1;
pub const TREMOVE: u8 = 122;
pub const RREMOVE: u8 = TREMOVE + 1;
pub const TSTAT: u8 = 124;
pub const RSTAT: u8 = TSTAT + 1;
pub const TWSTAT: u8 = 126;
pub const RWSTAT: u8 = TWSTAT + 1;

/// The tag a client uses for `Tversion`, which has no tag of its own
/// (it is sent before any tag is negotiated). `NOTAG` in the Plan 9
/// sources.
pub const NOTAG: u16 = 0xffff;

/// The tag a client uses for `Tflush` when flushing a message whose
/// tag is unknown. `NOFID` is the fid used for "no fid".
pub const NOFID: u32 = 0xffffffff;

// 9P Qid types.
pub const P9_QTDIR: u8 = 0x80;
pub const P9_QTAPPEND: u8 = 0x40;
pub const P9_QTEXCL: u8 = 0x20;
pub const P9_QTMOUNT: u8 = 0x10;
pub const P9_QTAUTH: u8 = 0x08;
pub const P9_QTTMP: u8 = 0x04;
pub const P9_QTSYMLINK: u8 = 0x02;
pub const P9_QTLINK: u8 = 0x01;
pub const P9_QTFILE: u8 = 0x00;

// 9P open/create mode bits (the low two bits are the access mode).
pub const P9_OREAD: u8 = 0;
pub const P9_OWRITE: u8 = 1;
pub const P9_ORDWR: u8 = 2;
pub const P9_OEXEC: u8 = 3;
pub const P9_OTRUNC: u8 = 0x10;
pub const P9_OCEXEC: u8 = 0x20;
pub const P9_ORCLOSE: u8 = 0x40;
pub const P9_OAPPEND: u8 = 0x80;

// 9P permission bits (from Plan 9's `fcall.h` / `stat.h`).
pub const P9_DMDIR: u32 = 0x80000000;
pub const P9_DMAPPEND: u32 = 0x40000000;
pub const P9_DMEXCL: u32 = 0x20000000;
pub const P9_DMMOUNT: u32 = 0x10000000;
pub const P9_DMAUTH: u32 = 0x08000000;
pub const P9_DMTMP: u32 = 0x04000000;
pub const P9_DMSYMLINK: u32 = 0x02000000;
pub const P9_DMLINK: u32 = 0x01000000;
pub const P9_DMDEVICE: u32 = 0x00800000;
pub const P9_DMNAMEDPIPE: u32 = 0x00200000;
pub const P9_DMSOCKET: u32 = 0x00100000;
pub const P9_DMSETUID: u32 = 0x00080000;
pub const P9_DMSETGID: u32 = 0x00040000;

// ---------------------------------------------------------------------------
// Qid
// ---------------------------------------------------------------------------

/// A 9P qid: the server's unique identifier for a file. `ty` is the
/// file type (one of the `P9_QT*` constants), `version` changes when
/// the file changes, and `path` is unique per file on the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq, JetStreamWireFormat)]
pub struct Qid {
    /// File type.
    pub ty: u8,
    /// Version, changed by the server when the file changes.
    pub version: u32,
    /// Unique path number.
    pub path: u64,
}

impl Qid {
    /// A qid for a directory.
    pub fn dir(path: u64) -> Qid {
        Qid {
            ty: P9_QTDIR,
            version: 0,
            path,
        }
    }

    /// A qid for a regular file.
    pub fn file(path: u64) -> Qid {
        Qid {
            ty: P9_QTFILE,
            version: 0,
            path,
        }
    }

    /// Whether this qid is for a directory.
    pub fn is_dir(&self) -> bool {
        self.ty & P9_QTDIR != 0
    }
}

// ---------------------------------------------------------------------------
// Stat
// ---------------------------------------------------------------------------

/// A 9P stat: a directory entry. On the wire it is prefixed by a u16
/// `size` giving the length of everything after that size field, so
/// its `WireFormat` is hand-written rather than derived.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stat {
    /// File type (one of the `P9_QT*` constants).
    pub ty: u16,
    /// Device the file lives on.
    pub dev: u32,
    /// The file's qid.
    pub qid: Qid,
    /// Permissions and mode bits (`P9_DM*` plus the Unix rwx bits).
    pub mode: u32,
    /// Last access time (seconds since the epoch).
    pub atime: u32,
    /// Last modification time (seconds since the epoch).
    pub mtime: u32,
    /// Length in bytes.
    pub length: u64,
    /// File name.
    pub name: String,
    /// Owner.
    pub uid: String,
    /// Group.
    pub gid: String,
    /// User who last modified it.
    pub muid: String,
}

impl Stat {
    /// The size of everything after the leading u16 size field.
    fn inner_size(&self) -> u32 {
        // type[2] dev[4] qid[13] mode[4] atime[4] mtime[4] length[8]
        // plus the four strings (each a u16 length prefix plus bytes).
        2 + 4
            + 13
            + 4
            + 4
            + 4
            + 8
            + self.name.byte_size()
            + self.uid.byte_size()
            + self.gid.byte_size()
            + self.muid.byte_size()
    }
}

impl WireFormat for Stat {
    fn byte_size(&self) -> u32 {
        // The leading u16 size field plus the rest.
        2 + self.inner_size()
    }

    fn encode<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        let inner = self.inner_size();
        if inner > u16::MAX as u32 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "stat is too large",
            ));
        }
        (inner as u16).encode(writer)?;
        self.ty.encode(writer)?;
        self.dev.encode(writer)?;
        self.qid.encode(writer)?;
        self.mode.encode(writer)?;
        self.atime.encode(writer)?;
        self.mtime.encode(writer)?;
        self.length.encode(writer)?;
        self.name.encode(writer)?;
        self.uid.encode(writer)?;
        self.gid.encode(writer)?;
        self.muid.encode(writer)?;
        Ok(())
    }

    fn decode<R: Read>(reader: &mut R) -> io::Result<Self> {
        let size: u16 = WireFormat::decode(reader)?;
        let ty: u16 = WireFormat::decode(reader)?;
        let dev: u32 = WireFormat::decode(reader)?;
        let qid: Qid = WireFormat::decode(reader)?;
        let mode: u32 = WireFormat::decode(reader)?;
        let atime: u32 = WireFormat::decode(reader)?;
        let mtime: u32 = WireFormat::decode(reader)?;
        let length: u64 = WireFormat::decode(reader)?;
        let name: String = WireFormat::decode(reader)?;
        let uid: String = WireFormat::decode(reader)?;
        let gid: String = WireFormat::decode(reader)?;
        let muid: String = WireFormat::decode(reader)?;
        let stat = Stat {
            ty,
            dev,
            qid,
            mode,
            atime,
            mtime,
            length,
            name,
            uid,
            gid,
            muid,
        };
        // The size prefix must agree with what the fields actually
        // decode to; a peer that lies about it is malformed.
        if stat.inner_size() != size as u32 {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "stat size does not match its fields",
            ));
        }
        Ok(stat)
    }
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

/// A 9P2000 request (a `T*` message). The type tag on the wire is the
/// message type number (`TVERSION` etc.), not a variant index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tmessage {
    /// `Tversion`: negotiate the message size and version.
    Version { msize: u32, version: String },
    /// `Tauth`: obtain an authentication fid.
    Auth {
        afid: u32,
        uname: String,
        aname: String,
    },
    /// `Tattach`: attach a fid to the file tree.
    Attach {
        fid: u32,
        afid: u32,
        uname: String,
        aname: String,
    },
    /// `Tflush`: abort a request in flight.
    Flush { oldtag: u16 },
    /// `Twalk`: walk a fid to a new path.
    Walk {
        fid: u32,
        newfid: u32,
        wname: Vec<String>,
    },
    /// `Topen`: open a file for I/O.
    Open { fid: u32, mode: u8 },
    /// `Tcreate`: create a file.
    Create {
        fid: u32,
        name: String,
        perm: u32,
        mode: u8,
    },
    /// `Tread`: read from a file.
    Read { fid: u32, offset: u64, count: u32 },
    /// `Twrite`: write to a file.
    Write { fid: u32, offset: u64, data: Data },
    /// `Tclunk`: forget a fid.
    Clunk { fid: u32 },
    /// `Tremove`: remove a file.
    Remove { fid: u32 },
    /// `Tstat`: stat a file.
    Stat { fid: u32 },
    /// `Twstat`: set a file's stat.
    Wstat { fid: u32, stat: Stat },
}

impl Tmessage {
    /// The message type number for this request.
    pub fn msg_type(&self) -> u8 {
        match self {
            Tmessage::Version { .. } => TVERSION,
            Tmessage::Auth { .. } => TAUTH,
            Tmessage::Attach { .. } => TATTACH,
            Tmessage::Flush { .. } => TFLUSH,
            Tmessage::Walk { .. } => TWALK,
            Tmessage::Open { .. } => TOPEN,
            Tmessage::Create { .. } => TCREATE,
            Tmessage::Read { .. } => TREAD,
            Tmessage::Write { .. } => TWRITE,
            Tmessage::Clunk { .. } => TCLUNK,
            Tmessage::Remove { .. } => TREMOVE,
            Tmessage::Stat { .. } => TSTAT,
            Tmessage::Wstat { .. } => TWSTAT,
        }
    }

    /// The size of the message body (everything after the type tag).
    fn body_size(&self) -> u32 {
        match self {
            Tmessage::Version { msize, version } => {
                msize.byte_size() + version.byte_size()
            }
            Tmessage::Auth { afid, uname, aname } => {
                afid.byte_size() + uname.byte_size() + aname.byte_size()
            }
            Tmessage::Attach {
                fid,
                afid,
                uname,
                aname,
            } => {
                fid.byte_size()
                    + afid.byte_size()
                    + uname.byte_size()
                    + aname.byte_size()
            }
            Tmessage::Flush { oldtag } => oldtag.byte_size(),
            Tmessage::Walk { fid, newfid, wname } => {
                fid.byte_size() + newfid.byte_size() + wname.byte_size()
            }
            Tmessage::Open { fid, mode } => fid.byte_size() + mode.byte_size(),
            Tmessage::Create {
                fid,
                name,
                perm,
                mode,
            } => {
                fid.byte_size()
                    + name.byte_size()
                    + perm.byte_size()
                    + mode.byte_size()
            }
            Tmessage::Read { fid, offset, count } => {
                fid.byte_size() + offset.byte_size() + count.byte_size()
            }
            Tmessage::Write { fid, offset, data } => {
                fid.byte_size() + offset.byte_size() + data.byte_size()
            }
            Tmessage::Clunk { fid } => fid.byte_size(),
            Tmessage::Remove { fid } => fid.byte_size(),
            Tmessage::Stat { fid } => fid.byte_size(),
            Tmessage::Wstat { fid, stat } => fid.byte_size() + stat.byte_size(),
        }
    }

    fn encode_body<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        match self {
            Tmessage::Version { msize, version } => {
                msize.encode(writer)?;
                version.encode(writer)?;
            }
            Tmessage::Auth { afid, uname, aname } => {
                afid.encode(writer)?;
                uname.encode(writer)?;
                aname.encode(writer)?;
            }
            Tmessage::Attach {
                fid,
                afid,
                uname,
                aname,
            } => {
                fid.encode(writer)?;
                afid.encode(writer)?;
                uname.encode(writer)?;
                aname.encode(writer)?;
            }
            Tmessage::Flush { oldtag } => {
                oldtag.encode(writer)?;
            }
            Tmessage::Walk { fid, newfid, wname } => {
                fid.encode(writer)?;
                newfid.encode(writer)?;
                wname.encode(writer)?;
            }
            Tmessage::Open { fid, mode } => {
                fid.encode(writer)?;
                mode.encode(writer)?;
            }
            Tmessage::Create {
                fid,
                name,
                perm,
                mode,
            } => {
                fid.encode(writer)?;
                name.encode(writer)?;
                perm.encode(writer)?;
                mode.encode(writer)?;
            }
            Tmessage::Read { fid, offset, count } => {
                fid.encode(writer)?;
                offset.encode(writer)?;
                count.encode(writer)?;
            }
            Tmessage::Write { fid, offset, data } => {
                fid.encode(writer)?;
                offset.encode(writer)?;
                data.encode(writer)?;
            }
            Tmessage::Clunk { fid } => {
                fid.encode(writer)?;
            }
            Tmessage::Remove { fid } => {
                fid.encode(writer)?;
            }
            Tmessage::Stat { fid } => {
                fid.encode(writer)?;
            }
            Tmessage::Wstat { fid, stat } => {
                fid.encode(writer)?;
                stat.encode(writer)?;
            }
        }
        Ok(())
    }
}

impl Tmessage {
    /// Decode a request body whose type byte has already been read.
    /// The frame decoder reads the type before the tag, so the body
    /// is decoded separately from the type.
    fn decode_body<R: Read>(ty: u8, reader: &mut R) -> io::Result<Self> {
        match ty {
            TVERSION => {
                let msize: u32 = WireFormat::decode(reader)?;
                let version: String = WireFormat::decode(reader)?;
                Ok(Tmessage::Version { msize, version })
            }
            TAUTH => {
                let afid: u32 = WireFormat::decode(reader)?;
                let uname: String = WireFormat::decode(reader)?;
                let aname: String = WireFormat::decode(reader)?;
                Ok(Tmessage::Auth { afid, uname, aname })
            }
            TATTACH => {
                let fid: u32 = WireFormat::decode(reader)?;
                let afid: u32 = WireFormat::decode(reader)?;
                let uname: String = WireFormat::decode(reader)?;
                let aname: String = WireFormat::decode(reader)?;
                Ok(Tmessage::Attach {
                    fid,
                    afid,
                    uname,
                    aname,
                })
            }
            TFLUSH => {
                let oldtag: u16 = WireFormat::decode(reader)?;
                Ok(Tmessage::Flush { oldtag })
            }
            TWALK => {
                let fid: u32 = WireFormat::decode(reader)?;
                let newfid: u32 = WireFormat::decode(reader)?;
                let wname: Vec<String> = WireFormat::decode(reader)?;
                Ok(Tmessage::Walk { fid, newfid, wname })
            }
            TOPEN => {
                let fid: u32 = WireFormat::decode(reader)?;
                let mode: u8 = WireFormat::decode(reader)?;
                Ok(Tmessage::Open { fid, mode })
            }
            TCREATE => {
                let fid: u32 = WireFormat::decode(reader)?;
                let name: String = WireFormat::decode(reader)?;
                let perm: u32 = WireFormat::decode(reader)?;
                let mode: u8 = WireFormat::decode(reader)?;
                Ok(Tmessage::Create {
                    fid,
                    name,
                    perm,
                    mode,
                })
            }
            TREAD => {
                let fid: u32 = WireFormat::decode(reader)?;
                let offset: u64 = WireFormat::decode(reader)?;
                let count: u32 = WireFormat::decode(reader)?;
                Ok(Tmessage::Read { fid, offset, count })
            }
            TWRITE => {
                let fid: u32 = WireFormat::decode(reader)?;
                let offset: u64 = WireFormat::decode(reader)?;
                let data: Data = WireFormat::decode(reader)?;
                Ok(Tmessage::Write { fid, offset, data })
            }
            TCLUNK => {
                let fid: u32 = WireFormat::decode(reader)?;
                Ok(Tmessage::Clunk { fid })
            }
            TREMOVE => {
                let fid: u32 = WireFormat::decode(reader)?;
                Ok(Tmessage::Remove { fid })
            }
            TSTAT => {
                let fid: u32 = WireFormat::decode(reader)?;
                Ok(Tmessage::Stat { fid })
            }
            TWSTAT => {
                let fid: u32 = WireFormat::decode(reader)?;
                let stat: Stat = WireFormat::decode(reader)?;
                Ok(Tmessage::Wstat { fid, stat })
            }
            _ => Err(io::Error::new(
                ErrorKind::InvalidData,
                "unknown 9P2000 request type",
            )),
        }
    }
}

impl WireFormat for Tmessage {
    fn byte_size(&self) -> u32 {
        // The type tag plus the body.
        1 + self.body_size()
    }

    fn encode<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        self.msg_type().encode(writer)?;
        self.encode_body(writer)
    }

    fn decode<R: Read>(reader: &mut R) -> io::Result<Self> {
        let ty: u8 = WireFormat::decode(reader)?;
        Tmessage::decode_body(ty, reader)
    }
}

/// A 9P2000 response (an `R*` message). Errors are `Rerror` with a
/// string, not a numeric code — that is 9P2000, not 9P2000.L.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rmessage {
    /// `Rversion`: the negotiated message size and version.
    Version { msize: u32, version: String },
    /// `Rauth`: the authentication qid.
    Auth { aqid: Qid },
    /// `Rattach`: the root qid.
    Attach { qid: Qid },
    /// `Rerror`: an error, as a human-readable string.
    Error { ename: String },
    /// `Rflush`: the flushed request is done.
    Flush,
    /// `Rwalk`: the qids walked to.
    Walk { qid: Vec<Qid> },
    /// `Ropen`: the opened qid and the server's iounit.
    Open { qid: Qid, iounit: u32 },
    /// `Rcreate`: the created qid and the server's iounit.
    Create { qid: Qid, iounit: u32 },
    /// `Rread`: the bytes read.
    Read { data: Data },
    /// `Rwrite`: how many bytes were written.
    Write { count: u32 },
    /// `Rclunk`: the fid is forgotten.
    Clunk,
    /// `Rremove`: the file is removed.
    Remove,
    /// `Rstat`: the file's stat.
    Stat { stat: Stat },
    /// `Rwstat`: the stat was set.
    Wstat,
}

impl Rmessage {
    /// The message type number for this response.
    pub fn msg_type(&self) -> u8 {
        match self {
            Rmessage::Version { .. } => RVERSION,
            Rmessage::Auth { .. } => RAUTH,
            Rmessage::Attach { .. } => RATTACH,
            Rmessage::Error { .. } => RERROR,
            Rmessage::Flush => RFLUSH,
            Rmessage::Walk { .. } => RWALK,
            Rmessage::Open { .. } => ROPEN,
            Rmessage::Create { .. } => RCREATE,
            Rmessage::Read { .. } => RREAD,
            Rmessage::Write { .. } => RWRITE,
            Rmessage::Clunk => RCLUNK,
            Rmessage::Remove => RREMOVE,
            Rmessage::Stat { .. } => RSTAT,
            Rmessage::Wstat => RWSTAT,
        }
    }

    /// The size of the message body (everything after the type tag).
    fn body_size(&self) -> u32 {
        match self {
            Rmessage::Version { msize, version } => {
                msize.byte_size() + version.byte_size()
            }
            Rmessage::Auth { aqid } => aqid.byte_size(),
            Rmessage::Attach { qid } => qid.byte_size(),
            Rmessage::Error { ename } => ename.byte_size(),
            Rmessage::Flush => 0,
            Rmessage::Walk { qid } => qid.byte_size(),
            Rmessage::Open { qid, iounit } => {
                qid.byte_size() + iounit.byte_size()
            }
            Rmessage::Create { qid, iounit } => {
                qid.byte_size() + iounit.byte_size()
            }
            Rmessage::Read { data } => data.byte_size(),
            Rmessage::Write { count } => count.byte_size(),
            Rmessage::Clunk => 0,
            Rmessage::Remove => 0,
            Rmessage::Stat { stat } => stat.byte_size(),
            Rmessage::Wstat => 0,
        }
    }

    fn encode_body<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        match self {
            Rmessage::Version { msize, version } => {
                msize.encode(writer)?;
                version.encode(writer)?;
            }
            Rmessage::Auth { aqid } => {
                aqid.encode(writer)?;
            }
            Rmessage::Attach { qid } => {
                qid.encode(writer)?;
            }
            Rmessage::Error { ename } => {
                ename.encode(writer)?;
            }
            Rmessage::Flush => {}
            Rmessage::Walk { qid } => {
                qid.encode(writer)?;
            }
            Rmessage::Open { qid, iounit } => {
                qid.encode(writer)?;
                iounit.encode(writer)?;
            }
            Rmessage::Create { qid, iounit } => {
                qid.encode(writer)?;
                iounit.encode(writer)?;
            }
            Rmessage::Read { data } => {
                data.encode(writer)?;
            }
            Rmessage::Write { count } => {
                count.encode(writer)?;
            }
            Rmessage::Clunk => {}
            Rmessage::Remove => {}
            Rmessage::Stat { stat } => {
                stat.encode(writer)?;
            }
            Rmessage::Wstat => {}
        }
        Ok(())
    }

    /// Whether this response is an error.
    pub fn is_error(&self) -> bool {
        matches!(self, Rmessage::Error { .. })
    }

    /// The error string, if this is an `Rerror`.
    pub fn error(&self) -> Option<&str> {
        match self {
            Rmessage::Error { ename } => Some(ename),
            _ => None,
        }
    }
}

impl Rmessage {
    /// Decode a response body whose type byte has already been read.
    /// The frame decoder reads the type before the tag, so the body
    /// is decoded separately from the type.
    fn decode_body<R: Read>(ty: u8, reader: &mut R) -> io::Result<Self> {
        match ty {
            RVERSION => {
                let msize: u32 = WireFormat::decode(reader)?;
                let version: String = WireFormat::decode(reader)?;
                Ok(Rmessage::Version { msize, version })
            }
            RAUTH => {
                let aqid: Qid = WireFormat::decode(reader)?;
                Ok(Rmessage::Auth { aqid })
            }
            RATTACH => {
                let qid: Qid = WireFormat::decode(reader)?;
                Ok(Rmessage::Attach { qid })
            }
            RERROR => {
                let ename: String = WireFormat::decode(reader)?;
                Ok(Rmessage::Error { ename })
            }
            RFLUSH => Ok(Rmessage::Flush),
            RWALK => {
                let qid: Vec<Qid> = WireFormat::decode(reader)?;
                Ok(Rmessage::Walk { qid })
            }
            ROPEN => {
                let qid: Qid = WireFormat::decode(reader)?;
                let iounit: u32 = WireFormat::decode(reader)?;
                Ok(Rmessage::Open { qid, iounit })
            }
            RCREATE => {
                let qid: Qid = WireFormat::decode(reader)?;
                let iounit: u32 = WireFormat::decode(reader)?;
                Ok(Rmessage::Create { qid, iounit })
            }
            RREAD => {
                let data: Data = WireFormat::decode(reader)?;
                Ok(Rmessage::Read { data })
            }
            RWRITE => {
                let count: u32 = WireFormat::decode(reader)?;
                Ok(Rmessage::Write { count })
            }
            RCLUNK => Ok(Rmessage::Clunk),
            RREMOVE => Ok(Rmessage::Remove),
            RSTAT => {
                let stat: Stat = WireFormat::decode(reader)?;
                Ok(Rmessage::Stat { stat })
            }
            RWSTAT => Ok(Rmessage::Wstat),
            _ => Err(io::Error::new(
                ErrorKind::InvalidData,
                "unknown 9P2000 response type",
            )),
        }
    }
}

impl WireFormat for Rmessage {
    fn byte_size(&self) -> u32 {
        1 + self.body_size()
    }

    fn encode<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        self.msg_type().encode(writer)?;
        self.encode_body(writer)
    }

    fn decode<R: Read>(reader: &mut R) -> io::Result<Self> {
        let ty: u8 = WireFormat::decode(reader)?;
        Rmessage::decode_body(ty, reader)
    }
}

// ---------------------------------------------------------------------------
// Framing
// ---------------------------------------------------------------------------

/// A framed request: `size[4] type[1] tag[2] body`. `size` covers
/// the whole frame including itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tframe {
    pub tag: u16,
    pub msg: Tmessage,
}

/// A framed response: `size[4] type[1] tag[2] body`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rframe {
    pub tag: u16,
    pub msg: Rmessage,
}

impl WireFormat for Tframe {
    fn byte_size(&self) -> u32 {
        // size[4] type[1] tag[2] body. The message's byte_size
        // already includes its type tag.
        4 + 2 + self.msg.byte_size()
    }

    fn encode<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        // The type byte comes before the tag on the wire.
        self.byte_size().encode(writer)?;
        self.msg.msg_type().encode(writer)?;
        self.tag.encode(writer)?;
        self.msg.encode_body(writer)
    }

    fn decode<R: Read>(reader: &mut R) -> io::Result<Self> {
        let size: u32 = WireFormat::decode(reader)?;
        let ty: u8 = WireFormat::decode(reader)?;
        let tag: u16 = WireFormat::decode(reader)?;
        let msg = Tmessage::decode_body(ty, reader)?;
        let frame = Tframe { tag, msg };
        if frame.byte_size() != size {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "frame size does not match its message",
            ));
        }
        Ok(frame)
    }
}

impl WireFormat for Rframe {
    fn byte_size(&self) -> u32 {
        4 + 2 + self.msg.byte_size()
    }

    fn encode<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        self.byte_size().encode(writer)?;
        self.msg.msg_type().encode(writer)?;
        self.tag.encode(writer)?;
        self.msg.encode_body(writer)
    }

    fn decode<R: Read>(reader: &mut R) -> io::Result<Self> {
        let size: u32 = WireFormat::decode(reader)?;
        let ty: u8 = WireFormat::decode(reader)?;
        let tag: u16 = WireFormat::decode(reader)?;
        let msg = Rmessage::decode_body(ty, reader)?;
        let frame = Rframe { tag, msg };
        if frame.byte_size() != size {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "frame size does not match its message",
            ));
        }
        Ok(frame)
    }
}

/// Encode a request frame into a caller-owned buffer. Returns the
/// number of bytes written. Fails with `WriteZero` if the buffer is
/// too small — check `frame.byte_size()` first if the size is in
/// doubt.
pub fn encode_tframe(frame: &Tframe, buf: &mut [u8]) -> io::Result<usize> {
    let total = frame.byte_size() as usize;
    if buf.len() < total {
        return Err(io::Error::new(
            ErrorKind::WriteZero,
            "buffer too small for frame",
        ));
    }
    let mut out: &mut [u8] = buf;
    frame.encode(&mut out)?;
    Ok(total)
}

/// Encode a response frame into a caller-owned buffer. Returns the
/// number of bytes written.
pub fn encode_rframe(frame: &Rframe, buf: &mut [u8]) -> io::Result<usize> {
    let total = frame.byte_size() as usize;
    if buf.len() < total {
        return Err(io::Error::new(
            ErrorKind::WriteZero,
            "buffer too small for frame",
        ));
    }
    let mut out: &mut [u8] = buf;
    frame.encode(&mut out)?;
    Ok(total)
}

/// Decode a request frame from a buffer. Returns the frame and the
/// number of bytes consumed, so a stream can be parsed frame by
/// frame. Fails with `UnexpectedEof` if the buffer holds less than a
/// whole frame.
pub fn decode_tframe(buf: &[u8]) -> io::Result<(Tframe, usize)> {
    // The size field is the first four bytes; without them we cannot
    // even know how long the frame is.
    if buf.len() < 4 {
        return Err(io::Error::new(
            ErrorKind::UnexpectedEof,
            "buffer too short for a frame",
        ));
    }
    let size = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if size < 7 || size > MAX_MESSAGE_SIZE as usize {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "frame size out of range",
        ));
    }
    if buf.len() < size {
        return Err(io::Error::new(
            ErrorKind::UnexpectedEof,
            "buffer holds less than a whole frame",
        ));
    }
    let mut input: &[u8] = &buf[..size];
    let frame = Tframe::decode(&mut input)?;
    Ok((frame, size))
}

/// Decode a response frame from a buffer. Returns the frame and the
/// number of bytes consumed.
pub fn decode_rframe(buf: &[u8]) -> io::Result<(Rframe, usize)> {
    if buf.len() < 4 {
        return Err(io::Error::new(
            ErrorKind::UnexpectedEof,
            "buffer too short for a frame",
        ));
    }
    let size = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if size < 7 || size > MAX_MESSAGE_SIZE as usize {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "frame size out of range",
        ));
    }
    if buf.len() < size {
        return Err(io::Error::new(
            ErrorKind::UnexpectedEof,
            "buffer holds less than a whole frame",
        ));
    }
    let mut input: &[u8] = &buf[..size];
    let frame = Rframe::decode(&mut input)?;
    Ok((frame, size))
}

// ---------------------------------------------------------------------------
// Version negotiation
// ---------------------------------------------------------------------------

/// The outcome of version negotiation: the msize both sides agreed
/// on, and the version string (always `"9P2000"` here).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Negotiated {
    /// The agreed maximum message size.
    pub msize: u32,
    /// The agreed version string (`"9P2000"`).
    pub version: String,
}

/// Build the `Tversion` a client sends to start negotiation: our
/// offered msize and the version we want.
pub fn client_version(msize: u32) -> Tmessage {
    Tmessage::Version {
        msize,
        version: String::from(VERSION_9P2000),
    }
}

/// Why version negotiation failed. `Server` carries the server's own
/// `Rerror` string, so the caller can report it; `Protocol` is a
/// malformed or non-9P2000 reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VersionError {
    /// The server refused with an `Rerror`; the string is its message.
    Server(String),
    /// The reply was not a well-formed 9P2000 `Rversion`.
    Protocol(&'static str),
}

impl core::fmt::Display for VersionError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            VersionError::Server(ename) => f.write_str(ename),
            VersionError::Protocol(msg) => f.write_str(msg),
        }
    }
}

impl core::error::Error for VersionError {}

/// Negotiate the version from the server's `Rversion` reply, given
/// the msize we offered. The server may lower the msize but not raise
/// it, and it must answer `"9P2000"`; anything else (including
/// `"9P2000.L"`) is refused. An `Rerror` reply is returned as
/// `VersionError::Server` carrying the server's error string.
pub fn negotiate_version(
    offered_msize: u32,
    reply: &Rmessage,
) -> Result<Negotiated, VersionError> {
    match reply {
        Rmessage::Version { msize, version } => {
            if version != VERSION_9P2000 {
                return Err(VersionError::Protocol(
                    "server does not speak 9P2000",
                ));
            }
            if *msize == 0 || *msize > offered_msize {
                return Err(VersionError::Protocol(
                    "server msize is out of range",
                ));
            }
            Ok(Negotiated {
                msize: *msize,
                version: version.clone(),
            })
        }
        Rmessage::Error { ename } => Err(VersionError::Server(ename.clone())),
        _ => Err(VersionError::Protocol("expected Rversion")),
    }
}

// ---------------------------------------------------------------------------
// Session state
// ---------------------------------------------------------------------------

/// Minimal session state for one 9P connection: a tag allocator and
/// a fid table. This is the state the client cutover (slice 2) keeps
/// per mount; the server side (slice 3) keeps the same shape per
/// connection. It owns nothing but the fid table, and it never
/// touches the transport — the caller sends and receives frames.
#[derive(Debug, Default)]
pub struct Session {
    /// Next tag to hand out. Tags 0..=0xfffe are used; `NOTAG`
    /// (0xffff) is never handed out.
    next_tag: u16,
    /// Fids currently in use, in the order they were allocated.
    /// The table is the session's record of which fids are live; the
    /// caller owns the per-fid state (what the fid points at).
    fids: Vec<u32>,
}

impl Session {
    /// A new, empty session.
    pub fn new() -> Session {
        Session {
            next_tag: 0,
            fids: Vec::new(),
        }
    }

    /// Hand out the next tag. Tags wrap after 0xfffe; `NOTAG` is
    /// never returned. The caller must not have two requests in
    /// flight with the same tag.
    pub fn next_tag(&mut self) -> u16 {
        let tag = self.next_tag;
        self.next_tag = if self.next_tag >= 0xfffe {
            0
        } else {
            self.next_tag + 1
        };
        tag
    }

    /// Record a fid as live. Returns false if the fid is already in
    /// the table (a duplicate allocate is a caller bug).
    pub fn alloc_fid(&mut self, fid: u32) -> bool {
        if self.fids.contains(&fid) {
            return false;
        }
        self.fids.push(fid);
        true
    }

    /// Forget a fid. Returns false if it was not in the table.
    pub fn free_fid(&mut self, fid: u32) -> bool {
        if let Some(pos) = self.fids.iter().position(|f| *f == fid) {
            self.fids.remove(pos);
            true
        } else {
            false
        }
    }

    /// Whether a fid is live in this session.
    pub fn has_fid(&self, fid: u32) -> bool {
        self.fids.contains(&fid)
    }

    /// The fids live in this session, in allocation order.
    pub fn fids(&self) -> &[u32] {
        &self.fids
    }

    /// How many fids are live.
    pub fn fid_count(&self) -> usize {
        self.fids.len()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    fn roundtrip_t<T: WireFormat + PartialEq + core::fmt::Debug>(v: T) {
        let mut buf = [0u8; 512];
        let mut out: &mut [u8] = &mut buf;
        v.encode(&mut out).unwrap();
        let written = 512 - out.len();
        assert_eq!(written as u32, v.byte_size());
        let mut input: &[u8] = &buf[..written];
        assert_eq!(T::decode(&mut input).unwrap(), v);
        assert!(input.is_empty());
    }

    fn sample_stat() -> Stat {
        Stat {
            ty: P9_QTDIR as u16,
            dev: 0,
            qid: Qid::dir(42),
            mode: P9_DMDIR | 0o755,
            atime: 1_700_000_000,
            mtime: 1_700_000_100,
            length: 4096,
            name: String::from("bin"),
            uid: String::from("sevki"),
            gid: String::from("sevki"),
            muid: String::from("sevki"),
        }
    }

    #[test]
    fn qid_roundtrip() {
        roundtrip_t(Qid::dir(7));
        roundtrip_t(Qid::file(0xdeadbeef));
        roundtrip_t(Qid {
            ty: P9_QTSYMLINK,
            version: 3,
            path: u64::MAX,
        });
    }

    #[test]
    fn stat_roundtrip() {
        roundtrip_t(sample_stat());
        // A stat with empty strings and a zero length.
        roundtrip_t(Stat {
            ty: P9_QTFILE as u16,
            dev: 1,
            qid: Qid::file(0),
            mode: 0o644,
            atime: 0,
            mtime: 0,
            length: 0,
            name: String::new(),
            uid: String::new(),
            gid: String::new(),
            muid: String::new(),
        });
    }

    #[test]
    fn stat_size_prefix_is_checked() {
        let stat = sample_stat();
        let mut buf = [0u8; 512];
        let mut out: &mut [u8] = &mut buf;
        stat.encode(&mut out).unwrap();
        let written = 512 - out.len();
        // Corrupt the size prefix (first two bytes, little endian).
        buf[0] ^= 0x01;
        let mut input: &[u8] = &buf[..written];
        assert!(Stat::decode(&mut input).is_err());
    }

    #[test]
    fn tmessage_roundtrips() {
        roundtrip_t(Tmessage::Version {
            msize: 8192,
            version: String::from("9P2000"),
        });
        roundtrip_t(Tmessage::Auth {
            afid: NOFID,
            uname: String::from("sevki"),
            aname: String::from(""),
        });
        roundtrip_t(Tmessage::Attach {
            fid: 1,
            afid: NOFID,
            uname: String::from("sevki"),
            aname: String::from(""),
        });
        roundtrip_t(Tmessage::Flush { oldtag: 7 });
        roundtrip_t(Tmessage::Walk {
            fid: 1,
            newfid: 2,
            wname: vec![String::from("bin"), String::from("time")],
        });
        roundtrip_t(Tmessage::Walk {
            fid: 1,
            newfid: 2,
            wname: Vec::new(),
        });
        roundtrip_t(Tmessage::Open {
            fid: 2,
            mode: P9_OREAD,
        });
        roundtrip_t(Tmessage::Create {
            fid: 2,
            name: String::from("new"),
            perm: 0o644,
            mode: P9_OWRITE,
        });
        roundtrip_t(Tmessage::Read {
            fid: 2,
            offset: 0,
            count: 8192,
        });
        roundtrip_t(Tmessage::Write {
            fid: 2,
            offset: 0,
            data: Data(vec![1, 2, 3, 4]),
        });
        roundtrip_t(Tmessage::Clunk { fid: 2 });
        roundtrip_t(Tmessage::Remove { fid: 2 });
        roundtrip_t(Tmessage::Stat { fid: 2 });
        roundtrip_t(Tmessage::Wstat {
            fid: 2,
            stat: sample_stat(),
        });
    }

    #[test]
    fn rmessage_roundtrips() {
        roundtrip_t(Rmessage::Version {
            msize: 8192,
            version: String::from("9P2000"),
        });
        roundtrip_t(Rmessage::Auth {
            aqid: Qid::file(99),
        });
        roundtrip_t(Rmessage::Attach { qid: Qid::dir(1) });
        roundtrip_t(Rmessage::Error {
            ename: String::from("no such file"),
        });
        roundtrip_t(Rmessage::Flush);
        roundtrip_t(Rmessage::Walk {
            qid: vec![Qid::dir(1), Qid::file(2)],
        });
        roundtrip_t(Rmessage::Open {
            qid: Qid::file(2),
            iounit: 8192,
        });
        roundtrip_t(Rmessage::Create {
            qid: Qid::file(3),
            iounit: 8192,
        });
        roundtrip_t(Rmessage::Read {
            data: Data(vec![9, 8, 7]),
        });
        roundtrip_t(Rmessage::Write { count: 3 });
        roundtrip_t(Rmessage::Clunk);
        roundtrip_t(Rmessage::Remove);
        roundtrip_t(Rmessage::Stat {
            stat: sample_stat(),
        });
        roundtrip_t(Rmessage::Wstat);
    }

    #[test]
    fn unknown_message_types_are_rejected() {
        // A Tmessage with a type byte that is not a 9P2000 request.
        // 12 is TLOPEN (a 9P2000.L message); the core must not accept it.
        let mut buf = [0u8; 4];
        buf[0] = 12; // TLOPEN
        let mut input: &[u8] = &buf;
        assert!(Tmessage::decode(&mut input).is_err());
        // 6 is TLERROR (also .L only).
        let mut buf = [0u8; 4];
        buf[0] = 6; // TLERROR
        let mut input: &[u8] = &buf;
        assert!(Tmessage::decode(&mut input).is_err());
        // 7 is RLERROR; the core must not accept it as a response.
        let mut buf = [0u8; 4];
        buf[0] = 7; // RLERROR
        let mut input: &[u8] = &buf;
        assert!(Rmessage::decode(&mut input).is_err());
    }

    #[test]
    fn frame_roundtrip_and_consumed_count() {
        let frame = Tframe {
            tag: 3,
            msg: Tmessage::Walk {
                fid: 1,
                newfid: 2,
                wname: vec![String::from("bin")],
            },
        };
        let mut buf = [0u8; 512];
        let n = encode_tframe(&frame, &mut buf).unwrap();
        assert_eq!(n as u32, frame.byte_size());
        // Two frames back to back decode one at a time.
        let mut two = [0u8; 1024];
        let n1 = encode_tframe(&frame, &mut two).unwrap();
        let n2 = encode_tframe(&frame, &mut two[n1..]).unwrap();
        let (f1, c1) = decode_tframe(&two[..n1 + n2]).unwrap();
        assert_eq!(c1, n1);
        assert_eq!(f1, frame);
        let (f2, c2) = decode_tframe(&two[n1..n1 + n2]).unwrap();
        assert_eq!(c2, n2);
        assert_eq!(f2, frame);
    }

    #[test]
    fn rframe_roundtrip() {
        let frame = Rframe {
            tag: 3,
            msg: Rmessage::Read {
                data: Data(vec![1, 2, 3]),
            },
        };
        let mut buf = [0u8; 512];
        let n = encode_rframe(&frame, &mut buf).unwrap();
        let (back, consumed) = decode_rframe(&buf[..n]).unwrap();
        assert_eq!(consumed, n);
        assert_eq!(back, frame);
    }

    #[test]
    fn frame_rejects_short_and_corrupt_input() {
        let frame = Tframe {
            tag: 1,
            msg: Tmessage::Stat { fid: 5 },
        };
        let mut buf = [0u8; 512];
        let n = encode_tframe(&frame, &mut buf).unwrap();
        // A truncated frame is UnexpectedEof.
        assert!(decode_tframe(&buf[..n - 1]).is_err());
        // Fewer than four bytes cannot even hold a size field.
        assert!(decode_tframe(&buf[..2]).is_err());
        // A frame whose size field lies is rejected.
        let mut bad = buf;
        bad[0] = 0xff;
        bad[1] = 0xff;
        assert!(decode_tframe(&bad[..n]).is_err());
        // A buffer too small to hold the frame fails to encode.
        let mut tiny = [0u8; 4];
        assert!(encode_tframe(&frame, &mut tiny).is_err());
    }

    #[test]
    fn version_negotiation() {
        // The client offers 9P2000 at 8192.
        let offer = client_version(8192);
        assert_eq!(
            offer,
            Tmessage::Version {
                msize: 8192,
                version: String::from("9P2000"),
            }
        );
        // The server accepts, lowering the msize.
        let reply = Rmessage::Version {
            msize: 4096,
            version: String::from("9P2000"),
        };
        let got = negotiate_version(8192, &reply).unwrap();
        assert_eq!(got.msize, 4096);
        assert_eq!(got.version, "9P2000");
        // The server may not raise the msize.
        let reply = Rmessage::Version {
            msize: 16384,
            version: String::from("9P2000"),
        };
        assert!(negotiate_version(8192, &reply).is_err());
        // The server may not answer with a different version.
        let reply = Rmessage::Version {
            msize: 8192,
            version: String::from("9P2000.L"),
        };
        assert!(negotiate_version(8192, &reply).is_err());
        // An unknown version is refused too.
        let reply = Rmessage::Version {
            msize: 8192,
            version: String::from("9P2000.u"),
        };
        assert!(negotiate_version(8192, &reply).is_err());
        // An Rerror is reported as an error, carrying the server's
        // own string.
        let reply = Rmessage::Error {
            ename: String::from("unknown version"),
        };
        assert_eq!(
            negotiate_version(8192, &reply),
            Err(VersionError::Server(String::from("unknown version")))
        );
        // A non-version reply is a protocol error.
        let reply = Rmessage::Flush;
        assert_eq!(
            negotiate_version(8192, &reply),
            Err(VersionError::Protocol("expected Rversion"))
        );
    }

    #[test]
    fn session_tags_and_fids() {
        let mut s = Session::new();
        assert_eq!(s.next_tag(), 0);
        assert_eq!(s.next_tag(), 1);
        assert_eq!(s.next_tag(), 2);
        // Tags never hand out NOTAG.
        s.next_tag = 0xfffe;
        assert_eq!(s.next_tag(), 0xfffe);
        assert_eq!(s.next_tag(), 0);
        // Fids.
        assert!(s.alloc_fid(1));
        assert!(s.alloc_fid(2));
        assert!(!s.alloc_fid(1));
        assert!(s.has_fid(1));
        assert!(!s.has_fid(9));
        assert_eq!(s.fid_count(), 2);
        assert_eq!(s.fids(), &[1, 2]);
        assert!(s.free_fid(1));
        assert!(!s.free_fid(1));
        assert_eq!(s.fids(), &[2]);
    }

    #[test]
    fn qid_helpers() {
        let d = Qid::dir(5);
        assert!(d.is_dir());
        assert_eq!(d.ty, P9_QTDIR);
        let f = Qid::file(5);
        assert!(!f.is_dir());
        assert_eq!(f.ty, P9_QTFILE);
    }

    #[test]
    fn wire_layout_spot_checks() {
        // Tversion on the wire: size[4] type[1] tag[2] msize[4]
        // version[s]. version "9P2000" is 6 bytes + u16 length = 8.
        // Total = 4 + 1 + 2 + 4 + 8 = 19.
        let frame = Tframe {
            tag: NOTAG,
            msg: Tmessage::Version {
                msize: 8192,
                version: String::from("9P2000"),
            },
        };
        assert_eq!(frame.byte_size(), 19);
        let mut buf = [0u8; 64];
        let n = encode_tframe(&frame, &mut buf).unwrap();
        assert_eq!(n, 19);
        // size = 19 little endian, type = 100, tag = 0xffff.
        assert_eq!(&buf[..7], &[19, 0, 0, 0, 100, 0xff, 0xff]);
        // msize 8192 = 0x2000 little endian.
        assert_eq!(&buf[7..11], &[0x00, 0x20, 0x00, 0x00]);
        // version: u16 length 6, then "9P2000".
        assert_eq!(&buf[11..13], &[6, 0]);
        assert_eq!(&buf[13..19], b"9P2000");
        // And it decodes back.
        let (back, consumed) = decode_tframe(&buf[..n]).unwrap();
        assert_eq!(consumed, 19);
        assert_eq!(back, frame);
    }

    #[test]
    fn error_message_is_a_string_not_a_code() {
        // 9P2000 errors carry a string. There is no numeric ecode
        // in this core; an Rerror round-trips as a string.
        let e = Rmessage::Error {
            ename: String::from("file not found"),
        };
        roundtrip_t(e);
        let e = Rmessage::Error {
            ename: String::from("permission denied"),
        };
        assert_eq!(e.error(), Some("permission denied"));
        assert!(e.is_error());
        assert!(!Rmessage::Flush.is_error());
        assert_eq!(Rmessage::Flush.error(), None);
    }
}
