# Migrating r9's 9P stack to JetStream

Coordination issue: [okmachina/r9#32](https://github.com/okmachina/r9/issues/32).
Slice 1 (protocol core) is done here; slices 2 and 3 follow.

## Dialect decision: 9P2000 only

The no-std core (`src/core.rs`) speaks **9P2000 only**. It negotiates the
version string `"9P2000"` and refuses anything else, including
`"9P2000.L"`. This is deliberate, not a gap:

- 9P2000.L is a different protocol, not a superset. It replaces
  `Topen`/`Tcreate`/`Tstat`/`Twstat` with `Tlopen`/`Tlcreate`/
  `Tgetattr`/`Tsetattr`, replaces directory reads (`Tread` returning
  `Stat` entries) with `Treaddir`, and replaces the `Rerror` string
  with a numeric `Rlerror` ecode. Substituting `.L` semantics would
  silently change what r9's mount client does.
- The `.L` implementation stays where it was, in the `std` half of
  this crate (`messages.rs`, `ninep_2000_l.rs`, `server.rs`), behind
  the `std` feature. It is not in the core and is not on the kernel
  path.

What the core preserves (9P2000 behaviour, not `.L`):

- The classic message set (`Tversion` … `Twstat`, plus `Rerror`).
- Errors as `Rerror` with a human-readable string (`ename`); there is
  no numeric ecode in the core.
- Directory reads as plain `Tread`s whose payload is a sequence of
  `Stat` entries; no `Treaddir`.
- `Topen`/`Tcreate` returning an `iounit`; `.L`'s `Tlopen`/`Tlcreate`
  do not.

## The split

`jetstream_9p` now has two halves, split by Cargo feature:

| Feature | What it is | Needs |
|---|---|---|
| `alloc` | The 9P2000 core: `src/core.rs` — message types, framing, version negotiation, session state. Caller-owned buffers. | `core` + `alloc` only |
| `std` (default, implies `alloc`) | The 9P2000.L message set (`messages.rs`), the async `NineP200L` trait (`ninep_2000_l.rs`), the `jetstream_rpc` server (`server.rs`). | `std`, `jetstream_rpc`, `jetstream_libc` |

`jetstream_wireformat` gained the same shape: an `alloc` feature
providing `WireFormat` for `String`, `Vec<T>`, `Data` and `Box<T>`
(`src/alloc_impls.rs`), implied by `std`. The decoders read with
`read_exact` into a buffer sized from the length prefix, because the
no-std `Read` has no `take` / `read_to_end` / `read_to_string`.
`P9String`, the collections and `Url` stay `std`-only. The
`JetStreamWireFormat` derive already emitted `jetstream_wireformat::io`
(PR #763), so it works in both modes with no change.

## The one I/O trait identity

Everything in the core is written against
`jetstream_wireformat::io::{Read, Write}`. With `std` those are
`std::io`; without `std` they are the minimal traits in
`jetstream_wireformat::io` — `Read` is `read_exact` only, `Write` is
`write_all` only, implemented for `&[u8]` and `&mut [u8]`. A transport
implements those two traits and nothing else. Buffers are always
caller-owned: `core::encode_tframe` / `encode_rframe` write into a
`&mut [u8]` and report the bytes written; `core::decode_tframe` /
`decode_rframe` read from a `&[u8]` and report the bytes consumed.
Nothing in the core allocates except the owned message fields
themselves (`String`, `Vec`, `Data`), which come from `alloc`.

## What the core provides

- `core::Qid`, `core::Stat` — the 9P2000 qid and directory entry
  (`Stat` is hand-encoded: a u16 size prefix over the fields, and the
  size is checked on decode).
- `core::Tmessage` / `core::Rmessage` — the full 9P2000 request and
  response sets, with the real message type numbers on the wire
  (100–127), not variant indexes.
- `core::Tframe` / `core::Rframe` — framed messages
  (`size[4] type[1] tag[2] body`), plus `encode_tframe`,
  `decode_tframe`, `encode_rframe`, `decode_rframe` over
  caller-owned buffers.
- `core::client_version` / `core::negotiate_version` — version
  negotiation. The server may lower the msize but not raise it, and
  must answer `"9P2000"`. An `Rerror` is returned as
  `VersionError::Server` carrying the server's string.
- `core::Session` — minimal session state: a tag allocator (never
  hands out `NOTAG`) and a fid table. It never touches the transport;
  the caller sends and receives frames.

## Verification (slice 1)

- `cargo test -p jetstream_wireformat -p jetstream_9p`: all pass
  (14 core tests: message/frame round-trips, the wire-layout spot
  check for `Tversion`, version negotiation including the
  `9P2000.L` refusal, `.L` type rejection, session tags/fids).
- `cargo check -p jetstream_9p --no-default-features --features alloc
  --target <aarch64-unknown-none|riscv64gc-unknown-none-elf|x86_64-unknown-none>`:
  clean on all three bare-metal targets (with the wireformat's
  crate-type temporarily set to `rlib` only — see below).
- r9 is untouched in this slice and still builds clean
  (`cargo xtask dist`, clippy, `cargo xtask test`).

Note on crate types: `jetstream_wireformat` and `jetstream_9p`
declare `crate-type = [..., "cdylib", ...]`, which needs a link step
and therefore an allocator and a panic handler. A bare-metal build
has to build only the `rlib` (r9's vendoring already does this for
the wireformat; it will do the same for `jetstream_9p`). That is a
packaging detail, not a code dependency: the core itself is
`no_std` + `alloc` clean.

## What slice 2 (client cutover) needs

Slice 2 replaces r9's local codec and RPC/session logic
(`port/src/fcall.rs`, `port/src/devmnt.rs`) with this core, keeping
`devmnt`, the `MOUNT` syscall and the `mount` program as adapters.
Concretely:

- Vendor `jetstream_9p` (and the `alloc` layer of
  `jetstream_wireformat`) into r9, the same way PR #31 vendored the
  wireformat. Build it with `default-features = false, features =
  ["alloc"]`, `crate-type = ["rlib"]`.
- Replace `fcall.rs`'s encode/decode with `core::Tmessage` /
  `core::Rmessage` and `core::{encode,decode}_{t,r}frame`. The
  negotiated `msize`, tag/fid lifecycle, error strings and
  mount/unmount behaviour must be preserved; reuse the existing
  regression tests in `port/src/fcall.rs` and `port/src/devmnt.rs`
  as the cutover baseline (they currently pass against the local
  codec).
- Replace the per-mount RPC/session state with `core::Session`
  (tag allocator + fid table) behind r9's mount lock. Keep the
  one-RPC-at-a-time serialisation (the deliberate departure from
  Plan 9's multiplexed reader loop); do not add a reader loop or
  `Tflush` handling in this slice unless the tests demand it.
- The transport adapter is r9's side: implement
  `jetstream_wireformat::io::{Read, Write}` (or a thin shim over
  them) around the channel r9 already reads/writes 9P frames on.
  The core never sees Tokio, QUIC or libc I/O.
- Do not change r9's syscall or namespace semantics, and do not add
  server/export paths (slice 3).
