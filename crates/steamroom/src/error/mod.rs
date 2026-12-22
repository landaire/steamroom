use crate::client::SessionEnd;
use crate::depot::AppId;
use crate::enums::EResultError;
use crate::messages::EMsg;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error(transparent)]
    Connection(#[from] ConnectionError),

    #[error(transparent)]
    Crypto(#[from] CryptoError),

    #[error("protobuf decode: {0}")]
    ProtobufDecode(#[from] prost::DecodeError),

    #[error(transparent)]
    Manifest(#[from] ManifestError),

    #[error("http: {0}")]
    Http(#[from] reqwest::Error),

    #[error("CDN returned HTTP {}", status.as_u16())]
    CdnStatus {
        status: reqwest::StatusCode,
        retry_after: Option<u64>,
    },

    /// The server did not take the connection or stopped sending. See
    /// [`CdnTimeouts`](crate::cdn::CdnTimeouts).
    #[error("CDN server {host} stopped responding")]
    CdnTimeout { host: String },

    #[error("io: {0}")]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    Parse(#[from] ParseError),

    #[error("KV decode: {0}")]
    Kv(#[from] crate::apps::KvDecodeError),
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConnectionError {
    #[error("unexpected emsg: expected {expected:?}, got {got:?}")]
    UnexpectedEMsg { expected: EMsg, got: EMsg },

    #[error("bad magic: {0:#010x}")]
    BadMagic(u32),

    #[error("packet too short: {len} bytes")]
    PacketTooShort { len: usize },

    #[error("DNS resolution failed")]
    DnsResolutionFailed,

    #[error("encryption failed")]
    EncryptionFailed,

    #[error("logon failed: {0:?}")]
    LogonFailed(EResultError),

    #[error("service method failed: {0:?}")]
    ServiceMethodFailed(EResultError),

    #[error("depot access denied: depot {0}")]
    DepotAccessDenied(u32),

    #[error("branch password rejected for app {app_id}: {result:?}")]
    BranchPasswordRejected { app_id: AppId, result: EResultError },

    #[error("private branch {branch:?} of app {app_id} denied: {result:?}")]
    PrivateBranchDenied {
        app_id: AppId,
        branch: String,
        result: EResultError,
    },

    #[error("server response missing required field: {0}")]
    MissingField(&'static str),

    #[error("server response field malformed: {0}")]
    MalformedField(&'static str),

    #[error(transparent)]
    Parse(#[from] ParseError),

    #[error("disconnected")]
    Disconnected,

    /// The session is over, or its connection ended before the login was
    /// complete; every call on the client fails with this. Log in again on a
    /// new connection.
    #[error("Steam session ended: {0}")]
    SessionEnded(#[source] SessionEnd),

    /// Steam did not respond in time before the login was complete. The
    /// connection cannot be used any more. A logged-in client reports
    /// `SessionEnded` instead.
    #[error("Steam did not respond in time")]
    NoAnswer,

    /// Steam reported that it could not work on the request.
    #[error("Steam reported that the request failed")]
    RequestFailed,

    #[error("this connection is already logged in")]
    AlreadyLoggedIn,

    /// The client was used outside a tokio runtime. It needs one for its
    /// deadlines and to keep a session alive.
    #[error("the Steam client needs a running tokio runtime")]
    NoRuntime,

    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CryptoError {
    #[error("invalid key length: {0}")]
    InvalidKeyLength(usize),

    #[error("decryption failed")]
    DecryptionFailed,

    #[error("invalid padding")]
    InvalidPadding,

    #[error("rsa: {0}")]
    Rsa(rsa::Error),
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ManifestError {
    #[error("invalid section magic: {0:#010x}")]
    InvalidMagic(u32),

    #[error("missing payload section")]
    MissingSection,

    #[error("checksum mismatch: expected {expected:#010x}, got {got:#010x}")]
    ChecksumMismatch { expected: u32, got: u32 },

    #[error("failed to decode protobuf section")]
    ProtobufDecode(#[from] prost::DecodeError),

    #[error("filename decryption failed")]
    DecryptFailed(#[from] CryptoError),

    #[error("invalid base64 in encrypted filename")]
    Base64Decode(#[from] base64::DecodeError),

    #[error("decrypted filename is not valid UTF-8")]
    InvalidFilename,
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ParseError {
    #[error("unexpected EOF")]
    UnexpectedEof,

    #[error("invalid protobuf header")]
    InvalidProtobufHeader,

    #[error("parse error: {0}")]
    Winnow(String),
}
