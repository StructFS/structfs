//! Error types for the Core layer.

use crate::format::Format;
use crate::path::{Path, PathError};

/// Stable semantic categories for value conversion and codec failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CodecErrorKind {
    /// The codec profile named by the input is not one this codec speaks.
    UnsupportedProfile,
    /// The input's envelope version is not one this codec reads.
    UnsupportedVersion,
    /// The bytes are not well-formed in the wire format.
    Syntax,
    /// A string is not valid Unicode (or not valid UTF-8 on the wire).
    InvalidUnicode,
    /// A well-formed node does not describe a valid Value (bad tag, shape).
    InvalidNode,
    /// A base64 payload does not decode.
    InvalidBase64,
    /// A map repeats a key.
    DuplicateKey,
    /// A number does not fit the target type.
    OutOfRange,
    /// The value has no representation in the format (encode side).
    UnsupportedValue,
    /// The value's shape does not match the requested type.
    TypeMismatch,
    /// An `Option` whose `Some` would encode the same as `None`
    /// (`Some(())`), so the two could not be told apart.
    AmbiguousOption,
    /// The input is valid but not in the canonical form the codec requires.
    Noncanonical,
    /// The input exceeds a configured size, depth or count limit.
    ResourceLimit,
    /// Reading or writing the underlying bytes failed.
    Io,
}

impl CodecErrorKind {
    /// Stable machine-readable name from the v1 specification.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnsupportedProfile => "unsupported_profile",
            Self::UnsupportedVersion => "unsupported_version",
            Self::Syntax => "syntax",
            Self::InvalidUnicode => "invalid_unicode",
            Self::InvalidNode => "invalid_node",
            Self::InvalidBase64 => "invalid_base64",
            Self::DuplicateKey => "duplicate_key",
            Self::OutOfRange => "out_of_range",
            Self::UnsupportedValue => "unsupported_value",
            Self::TypeMismatch => "type_mismatch",
            Self::AmbiguousOption => "ambiguous_option",
            Self::Noncanonical => "noncanonical",
            Self::ResourceLimit => "resource_limit",
            Self::Io => "io",
        }
    }
}

impl std::str::FromStr for CodecErrorKind {
    type Err = Error;

    /// Parse the machine-readable name produced by [`CodecErrorKind::as_str`].
    fn from_str(s: &str) -> Result<Self, Error> {
        Ok(match s {
            "unsupported_profile" => Self::UnsupportedProfile,
            "unsupported_version" => Self::UnsupportedVersion,
            "syntax" => Self::Syntax,
            "invalid_unicode" => Self::InvalidUnicode,
            "invalid_node" => Self::InvalidNode,
            "invalid_base64" => Self::InvalidBase64,
            "duplicate_key" => Self::DuplicateKey,
            "out_of_range" => Self::OutOfRange,
            "unsupported_value" => Self::UnsupportedValue,
            "type_mismatch" => Self::TypeMismatch,
            "ambiguous_option" => Self::AmbiguousOption,
            "noncanonical" => Self::Noncanonical,
            "resource_limit" => Self::ResourceLimit,
            "io" => Self::Io,
            other => {
                return Err(Error::invalid_argument(format!(
                    "unknown codec error kind '{other}'"
                )))
            }
        })
    }
}

/// Whether a codec error occurred during encoding or decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CodecOperation {
    /// Value to bytes.
    Encode,
    /// Bytes to Value.
    Decode,
}

impl CodecOperation {
    /// Stable machine-readable name (`encode` / `decode`).
    pub const fn as_str(self) -> &'static str {
        match self {
            CodecOperation::Encode => "encode",
            CodecOperation::Decode => "decode",
        }
    }
}

impl std::fmt::Display for CodecOperation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for CodecOperation {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Error> {
        match s {
            "encode" => Ok(Self::Encode),
            "decode" => Ok(Self::Decode),
            other => Err(Error::invalid_argument(format!(
                "unknown codec operation '{other}'"
            ))),
        }
    }
}

/// Errors at the Core layer.
///
/// These include semantic errors (invalid paths, codec failures) in addition
/// to the transport errors from the LL layer.
///
/// The typed variants (`NotFound`, `PermissionDenied`, `Conflict`,
/// `InvalidArgument`, `Overloaded`, `DeadlineExceeded`, `ResourceLimit`,
/// `Cancelled`) exist so that stores and transports can map errors
/// structurally instead of string-matching messages. Prefer them over
/// `Store` when one fits.
///
/// # `InvalidArgument` versus `Conflict`
///
/// The test is whether the store's state matters.
///
/// `InvalidArgument` means the *request itself* is malformed and would be
/// rejected no matter what the store currently holds: a zero page limit, a
/// config map missing its `type`, a `_N_` component that spells no key, a
/// mount name under a reserved prefix. Retrying without changing the request
/// cannot succeed.
///
/// `Conflict` means the request is well-formed but does not fit *existing or
/// concurrent state*: a stale version, a handle that already exists, a mount
/// name already taken, a page cursor past the end of the current listing, a
/// child set on what is currently a scalar, an array index beyond the
/// current end, deleting an array element other than the last. The same
/// request may succeed once the state changes.
///
/// Structural failures in path *syntax* are `Path`; a well-formed path that
/// no store is mounted for is `NoRoute`.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// Path validation error.
    Path(PathError),

    /// No route found for path (in overlay/mount stores).
    NoRoute { path: Path },

    /// Codec error during encode/decode.
    Codec {
        kind: CodecErrorKind,
        operation: CodecOperation,
        format: Format,
        message: String,
    },

    /// Format not supported by codec.
    UnsupportedFormat(Format),

    /// Error from the LL layer.
    Ll(structfs_ll_store::LLError),

    /// I/O error (filesystem, network).
    Io(std::io::Error),

    /// Store-specific error with context.
    Store {
        store: &'static str,
        operation: &'static str,
        message: String,
    },

    /// An operation referenced a path that does not exist.
    ///
    /// Note: `Reader::read` signals a missing path with `Ok(None)`; this
    /// variant is for operations that *require* the path to exist (writes
    /// to handles, deletes, remote calls).
    NotFound { path: Path },

    /// The caller is not allowed to perform this operation.
    PermissionDenied { message: String },

    /// The request does not fit concurrent or existing state (stale
    /// version, handle already exists, cursor past the end, child set on a
    /// scalar, redirect cycle).
    Conflict { message: String },

    /// The request is malformed independent of store state (zero page
    /// limit, invalid config, unparseable cursor, reserved name).
    InvalidArgument { message: String },

    /// The store is temporarily unable to accept the operation.
    Overloaded { message: String },

    /// The operation did not complete within its deadline.
    DeadlineExceeded { message: String },

    /// A resource limit was exceeded (size, depth, count, quota).
    ResourceLimit { message: String },

    /// The operation was cancelled — typically a parked read whose handle
    /// was released or whose store is shutting down.
    Cancelled { message: String },
}

impl Error {
    /// Create a store-specific error.
    pub fn store(store: &'static str, operation: &'static str, message: impl Into<String>) -> Self {
        Error::Store {
            store,
            operation,
            message: message.into(),
        }
    }

    /// Create a codec decode error.
    pub fn decode(format: Format, message: impl Into<String>) -> Self {
        Error::Codec {
            kind: CodecErrorKind::Syntax,
            operation: CodecOperation::Decode,
            format,
            message: message.into(),
        }
    }

    /// Create a codec encode error.
    pub fn encode(format: Format, message: impl Into<String>) -> Self {
        Error::Codec {
            kind: CodecErrorKind::UnsupportedValue,
            operation: CodecOperation::Encode,
            format,
            message: message.into(),
        }
    }

    /// Create a not-found error for a path.
    pub fn not_found(path: Path) -> Self {
        Error::NotFound { path }
    }

    /// Create a permission-denied error.
    pub fn permission_denied(message: impl Into<String>) -> Self {
        Error::PermissionDenied {
            message: message.into(),
        }
    }

    /// Create a conflict error.
    pub fn conflict(message: impl Into<String>) -> Self {
        Error::Conflict {
            message: message.into(),
        }
    }

    /// Create an invalid-argument error.
    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Error::InvalidArgument {
            message: message.into(),
        }
    }

    /// Create an overloaded error.
    pub fn overloaded(message: impl Into<String>) -> Self {
        Error::Overloaded {
            message: message.into(),
        }
    }

    /// Create a deadline-exceeded error.
    pub fn deadline_exceeded(message: impl Into<String>) -> Self {
        Error::DeadlineExceeded {
            message: message.into(),
        }
    }

    /// Create a resource-limit error.
    pub fn resource_limit(message: impl Into<String>) -> Self {
        Error::ResourceLimit {
            message: message.into(),
        }
    }

    /// Create a cancelled error.
    pub fn cancelled(message: impl Into<String>) -> Self {
        Error::Cancelled {
            message: message.into(),
        }
    }

    /// Whether this error is a cancellation.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Error::Cancelled { .. })
    }

    /// Whether this error is a not-found error.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Error::NotFound { .. })
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Path(e) => write!(f, "path error: {}", e),
            Error::NoRoute { path } => write!(f, "no route to {}", path),
            Error::Codec {
                operation,
                format,
                message,
                ..
            } => {
                write!(f, "{} failed for format {}: {}", operation, format, message)
            }
            Error::UnsupportedFormat(format) => {
                write!(f, "unsupported format: {}", format)
            }
            Error::Ll(e) => write!(f, "low-level error: {}", e),
            Error::Io(e) => write!(f, "I/O error: {}", e),
            Error::Store {
                store,
                operation,
                message,
            } => write!(f, "{}::{}: {}", store, operation, message),
            Error::NotFound { path } => write!(f, "not found: {}", path),
            Error::PermissionDenied { message } => write!(f, "permission denied: {}", message),
            Error::Conflict { message } => write!(f, "conflict: {}", message),
            Error::InvalidArgument { message } => write!(f, "invalid argument: {}", message),
            Error::Overloaded { message } => write!(f, "overloaded: {}", message),
            Error::DeadlineExceeded { message } => write!(f, "deadline exceeded: {}", message),
            Error::ResourceLimit { message } => write!(f, "resource limit: {}", message),
            Error::Cancelled { message } => write!(f, "cancelled: {}", message),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Path(e) => Some(e),
            Error::Ll(e) => Some(e),
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<PathError> for Error {
    fn from(e: PathError) -> Self {
        Error::Path(e)
    }
}

impl From<structfs_ll_store::LLError> for Error {
    fn from(e: structfs_ll_store::LLError) -> Self {
        Error::Ll(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

/// Optional, portable codec diagnostic. Unknown kinds remain printable and may
/// be ignored by older readers. This is diagnostic data, not provider identity.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct CodecDiagnostic {
    /// Human-readable detail, when the source error carried one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// [`CodecErrorKind::as_str`], or `unsupported_format` for
    /// [`Error::UnsupportedFormat`]; unknown kinds are kept as text.
    pub kind: String,
    /// [`CodecOperation::as_str`] (`encode`/`decode`), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    /// The format the codec was handling.
    pub format: Format,
}

impl Error {
    /// Portable diagnostic for codec-family errors; `None` for everything else.
    pub fn codec_diagnostic(&self) -> Option<CodecDiagnostic> {
        match self {
            Self::Codec {
                kind,
                operation,
                format,
                message,
            } => Some(CodecDiagnostic {
                message: Some(message.clone()),
                kind: kind.as_str().into(),
                operation: Some(operation.as_str().into()),
                format: format.clone(),
            }),
            Self::UnsupportedFormat(format) => Some(CodecDiagnostic {
                message: None,
                kind: "unsupported_format".into(),
                operation: None,
                format: format.clone(),
            }),
            _ => None,
        }
    }
}

impl CodecDiagnostic {
    /// Reconstruct the typed error, using `message` when the diagnostic
    /// carried none. Returns `None` for kinds or operations this version
    /// does not know.
    pub fn into_error(self, message: String) -> Option<Error> {
        if self.kind == "unsupported_format" {
            return Some(Error::UnsupportedFormat(self.format));
        }
        let kind: CodecErrorKind = self.kind.parse().ok()?;
        let operation: CodecOperation = self.operation.as_deref()?.parse().ok()?;
        Some(Error::Codec {
            kind,
            operation,
            format: self.format,
            message: self.message.unwrap_or(message),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error as StdError;

    #[test]
    fn error_display() {
        let e = Error::NoRoute {
            path: Path::parse("foo/bar").unwrap(),
        };
        assert_eq!(e.to_string(), "no route to foo/bar");

        let e = Error::UnsupportedFormat(Format::PROTOBUF);
        assert!(format!("{}", e).contains("protobuf"));
    }

    #[test]
    fn path_error_display() {
        let e = Error::Path(PathError::InvalidComponent {
            component: "bad".to_string(),
            position: 1,
            message: "invalid".to_string(),
        });
        assert!(format!("{}", e).contains("path error"));
    }

    #[test]
    fn codec_decode_error_display() {
        let e = Error::decode(Format::JSON, "unexpected token");
        let display = format!("{}", e);
        assert!(display.contains("decode"));
        assert!(display.contains("json"));
        assert!(display.contains("unexpected token"));
    }

    #[test]
    fn codec_encode_error_display() {
        let e = Error::encode(Format::CBOR, "serialization failed");
        let display = format!("{}", e);
        assert!(display.contains("encode"));
        assert!(display.contains("cbor"));
        assert!(display.contains("serialization failed"));
    }

    #[test]
    fn ll_error_display() {
        let ll_err = structfs_ll_store::LLError::NotSupported;
        let e = Error::Ll(ll_err);
        let display = format!("{}", e);
        assert!(display.contains("low-level error"));
    }

    #[test]
    fn store_error_display() {
        let e = Error::store("http_broker", "read", "Request 42 not found");
        assert_eq!(e.to_string(), "http_broker::read: Request 42 not found");
    }

    #[test]
    fn io_error_display() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "file not found");
        let e = Error::Io(io_err);
        let display = format!("{}", e);
        assert!(display.contains("I/O error"));
        assert!(display.contains("file not found"));
    }

    #[test]
    fn path_error_source() {
        let e = Error::Path(PathError::InvalidComponent {
            component: "bad-name".to_string(),
            position: 0,
            message: "test".to_string(),
        });
        assert!(StdError::source(&e).is_some());
    }

    #[test]
    fn ll_error_source() {
        let ll_err = structfs_ll_store::LLError::NotSupported;
        let e = Error::Ll(ll_err);
        assert!(StdError::source(&e).is_some());
    }

    #[test]
    fn io_error_source() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "file not found");
        let e = Error::Io(io_err);
        assert!(StdError::source(&e).is_some());
    }

    #[test]
    fn store_error_source_is_none() {
        let e = Error::store("test", "op", "message");
        assert!(StdError::source(&e).is_none());
    }

    #[test]
    fn path_error_conversion() {
        let path_err = PathError::InvalidComponent {
            component: "bad-name".to_string(),
            position: 0,
            message: "test".to_string(),
        };
        let e: Error = path_err.into();
        assert!(matches!(e, Error::Path(_)));
    }

    #[test]
    fn ll_error_conversion() {
        let ll_err = structfs_ll_store::LLError::ResourceExhausted;
        let e: Error = ll_err.into();
        assert!(matches!(e, Error::Ll(_)));
    }

    #[test]
    fn io_error_conversion() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "file not found");
        let e: Error = io_err.into();
        assert!(matches!(e, Error::Io(_)));
    }

    #[test]
    fn typed_variant_display() {
        let e = Error::not_found(Path::parse("users/123").unwrap());
        assert_eq!(e.to_string(), "not found: users/123");
        assert!(e.is_not_found());

        assert_eq!(
            Error::permission_denied("read-only mount").to_string(),
            "permission denied: read-only mount"
        );
        assert_eq!(
            Error::conflict("stale version").to_string(),
            "conflict: stale version"
        );
        assert_eq!(
            Error::overloaded("queue full").to_string(),
            "overloaded: queue full"
        );
        assert_eq!(
            Error::deadline_exceeded("10s elapsed").to_string(),
            "deadline exceeded: 10s elapsed"
        );
        assert_eq!(
            Error::resource_limit("frame too large").to_string(),
            "resource limit: frame too large"
        );
    }

    #[test]
    fn typed_variants_have_no_source() {
        assert!(StdError::source(&Error::conflict("x")).is_none());
        assert!(!Error::conflict("x").is_not_found());
    }

    #[test]
    fn invalid_argument_display() {
        let e = Error::invalid_argument("limit must be positive");
        assert_eq!(e.to_string(), "invalid argument: limit must be positive");
        assert!(matches!(e, Error::InvalidArgument { .. }));
        assert!(StdError::source(&e).is_none());
    }

    #[test]
    fn codec_error_kind_from_str_roundtrips() {
        let kinds = [
            CodecErrorKind::UnsupportedProfile,
            CodecErrorKind::UnsupportedVersion,
            CodecErrorKind::Syntax,
            CodecErrorKind::InvalidUnicode,
            CodecErrorKind::InvalidNode,
            CodecErrorKind::InvalidBase64,
            CodecErrorKind::DuplicateKey,
            CodecErrorKind::OutOfRange,
            CodecErrorKind::UnsupportedValue,
            CodecErrorKind::TypeMismatch,
            CodecErrorKind::AmbiguousOption,
            CodecErrorKind::Noncanonical,
            CodecErrorKind::ResourceLimit,
            CodecErrorKind::Io,
        ];
        for kind in kinds {
            assert_eq!(kind.as_str().parse::<CodecErrorKind>().unwrap(), kind);
        }
        assert!(matches!(
            "bogus".parse::<CodecErrorKind>(),
            Err(Error::InvalidArgument { .. })
        ));
        assert_eq!(
            "encode".parse::<CodecOperation>().unwrap(),
            CodecOperation::Encode
        );
        assert!("bogus".parse::<CodecOperation>().is_err());
    }

    #[test]
    fn codec_diagnostic_roundtrips_and_tolerates_missing_operation() {
        let e = Error::Codec {
            kind: CodecErrorKind::DuplicateKey,
            operation: CodecOperation::Decode,
            format: Format::JSON,
            message: "dup".to_string(),
        };
        let diagnostic = e.codec_diagnostic().unwrap();
        let json = serde_json::to_string(&diagnostic).unwrap();
        let back: CodecDiagnostic = serde_json::from_str(&json).unwrap();
        assert_eq!(back, diagnostic);
        assert!(matches!(
            back.into_error("fallback".into()),
            Some(Error::Codec {
                kind: CodecErrorKind::DuplicateKey,
                operation: CodecOperation::Decode,
                ..
            })
        ));

        // `operation` is optional on the wire.
        let sparse: CodecDiagnostic =
            serde_json::from_str(r#"{"kind":"syntax","format":"application/json"}"#).unwrap();
        assert_eq!(sparse.operation, None);
        assert!(sparse.clone().into_error("m".into()).is_none());
        let unsupported: CodecDiagnostic =
            serde_json::from_str(r#"{"kind":"unsupported_format","format":"application/cbor"}"#)
                .unwrap();
        assert!(matches!(
            unsupported.into_error("m".into()),
            Some(Error::UnsupportedFormat(f)) if f == Format::CBOR
        ));
        assert!(Error::conflict("x").codec_diagnostic().is_none());
    }

    #[test]
    fn codec_operation_display() {
        assert_eq!(CodecOperation::Encode.to_string(), "encode");
        assert_eq!(CodecOperation::Decode.to_string(), "decode");
    }

    #[test]
    fn codec_error_with_operation() {
        let e = Error::Codec {
            kind: CodecErrorKind::Syntax,
            operation: CodecOperation::Decode,
            format: Format::JSON,
            message: "test".to_string(),
        };
        assert!(matches!(
            e,
            Error::Codec {
                operation: CodecOperation::Decode,
                ..
            }
        ));
    }
}
