//! WASI preview1 errno values (the subset the shim produces, plus the
//! type). Numbering per the WASI preview1 specification.

/// A WASI errno.
pub type Errno = u16;

pub const SUCCESS: Errno = 0;
pub const ACCES: Errno = 2;
pub const AGAIN: Errno = 6;
pub const BADF: Errno = 8;
pub const EXIST: Errno = 20;
/// File too large: a write would grow a file past the shim's size cap.
pub const FBIG: Errno = 22;
pub const INTR: Errno = 27;
pub const INVAL: Errno = 28;
pub const IO: Errno = 29;
pub const NOENT: Errno = 44;
/// No space left: a store refused the operation at a configured resource
/// limit (`resource_limit`). A file write past the size cap is `FBIG`.
pub const NOSPC: Errno = 51;
pub const NOSYS: Errno = 52;
pub const NOTSUP: Errno = 58;
/// Value too large: a file offset is not representable (seek arithmetic).
pub const OVERFLOW: Errno = 61;
pub const TIMEDOUT: Errno = 73;
pub const NOTCAPABLE: Errno = 76;
