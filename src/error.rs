//! Errore del programma: sempre un messaggio in italiano, mai un panico.

use std::fmt;

#[derive(Debug)]
pub enum Error {
    Msg(String),
    Io(std::io::Error),
    /// L'utente ha premuto Ferma.
    Cancelled,
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Msg(m) => f.write_str(m),
            Error::Io(e) => write!(f, "Errore del disco: {e}"),
            Error::Cancelled => f.write_str("Operazione annullata"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl Error {
    pub fn msg(s: impl Into<String>) -> Self {
        Error::Msg(s.into())
    }
}
