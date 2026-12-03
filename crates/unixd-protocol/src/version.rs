//! Monotonic protocol versions and inclusive compatibility ranges.

use std::{error, fmt};

use serde::{Deserialize, Serialize};

/// Monotonic protocol version number carried in handshakes and RPC frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Protocol(u32);

impl Protocol {
    /// Creates a protocol version number.
    #[must_use]
    pub const fn new(number: u32) -> Self {
        Self(number)
    }

    /// Returns the raw integer version.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}", self.0)
    }
}

/// Returned when constructing a [`ProtocolRange`] with `min > max`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidRangeError {
    /// Minimum requested protocol.
    pub min: Protocol,
    /// Maximum requested protocol.
    pub max: Protocol,
}

impl fmt::Display for InvalidRangeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid protocol range: min {} exceeds max {}",
            self.min, self.max
        )
    }
}

impl error::Error for InvalidRangeError {}

/// Inclusive range of protocol versions a daemon accepts (`min..=max`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProtocolRange {
    min: Protocol,
    max: Protocol,
}

/// Result of comparing a client's requested [`Protocol`] against a server's
/// [`ProtocolRange`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Negotiation {
    /// Client's protocol sits inside `min..=max` and is admitted at that
    /// version.
    Admitted(Protocol),
    /// Client speaks a protocol older than `min`.
    ClientOlder,
    /// Client speaks a protocol newer than `max`.
    ClientNewer,
}

impl ProtocolRange {
    /// Creates a range admitting only `protocol`.
    #[must_use]
    pub const fn exact(protocol: Protocol) -> Self {
        Self {
            min: protocol,
            max: protocol,
        }
    }

    /// Creates an inclusive range `min..=max`.
    ///
    /// # Errors
    ///
    /// [`InvalidRangeError`] when `min > max`.
    pub const fn try_new(min: Protocol, max: Protocol) -> Result<Self, InvalidRangeError> {
        if min.0 > max.0 {
            return Err(InvalidRangeError { min, max });
        }
        Ok(Self { min, max })
    }

    /// Minimum admitted protocol version.
    #[must_use]
    pub const fn min(self) -> Protocol {
        self.min
    }

    /// Maximum admitted protocol version.
    #[must_use]
    pub const fn max(self) -> Protocol {
        self.max
    }

    /// Returns whether `protocol` falls within `min..=max`.
    #[must_use]
    pub const fn contains(self, protocol: Protocol) -> bool {
        protocol.0 >= self.min.0 && protocol.0 <= self.max.0
    }

    /// Compares a client's requested `protocol` against this range.
    #[must_use]
    pub const fn negotiate(self, client: Protocol) -> Negotiation {
        if client.0 < self.min.0 {
            Negotiation::ClientOlder
        } else if client.0 > self.max.0 {
            Negotiation::ClientNewer
        } else {
            Negotiation::Admitted(client)
        }
    }
}

impl From<Protocol> for ProtocolRange {
    fn from(protocol: Protocol) -> Self {
        Self::exact(protocol)
    }
}

impl fmt::Display for ProtocolRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.min == self.max {
            write!(f, "{}", self.min)
        } else {
            write!(f, "{}..={}", self.min, self.max)
        }
    }
}
