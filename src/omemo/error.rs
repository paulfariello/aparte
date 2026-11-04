use std::fmt;

#[derive(Debug)]
pub enum Error {
    InvalidKey(&'static str),
    InvalidMessage(&'static str),
    InvalidState(&'static str),
    InvalidSignature,
    BadMac,
    DuplicateMessage { chain_index: u32, counter: u32 },
    TooFarAhead { chain_index: u32, counter: u32 },
    SessionNotFound(String),
    UntrustedIdentity(String),
    Store(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKey(why) => write!(f, "invalid key: {why}"),
            Self::InvalidMessage(why) => write!(f, "invalid message: {why}"),
            Self::InvalidState(why) => write!(f, "invalid session state: {why}"),
            Self::InvalidSignature => write!(f, "signature verification failed"),
            Self::BadMac => write!(f, "message authentication failed"),
            Self::DuplicateMessage {
                chain_index,
                counter,
            } => write!(
                f,
                "message with old counter {chain_index} > {counter} (duplicate or too old)"
            ),
            Self::TooFarAhead {
                chain_index,
                counter,
            } => write!(
                f,
                "message counter {counter} too far ahead of chain index {chain_index}"
            ),
            Self::SessionNotFound(address) => write!(f, "no session for {address}"),
            Self::UntrustedIdentity(address) => write!(f, "untrusted identity for {address}"),
            Self::Store(why) => write!(f, "store failure: {why}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<anyhow::Error> for Error {
    /// Keeps decode errors raised under the storage layer distinguishable from I/O failures.
    fn from(err: anyhow::Error) -> Self {
        err.downcast::<Self>()
            .unwrap_or_else(|err| Self::Store(format!("{err:#}")))
    }
}
