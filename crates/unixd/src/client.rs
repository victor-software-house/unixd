//! Blocking session connector, hardened `AutoStart`, 64 KiB buffered
//! [`SessionClient`], and owned [`ReconnectingLink`].

mod connector;
mod error;
mod link;

pub use connector::{AutoStart, ConnectOutcome, Connector, SessionClient};
pub use error::ConnectError;
pub use link::{LinkConfig, LinkEvent, LinkHandle, ReconnectingLink};
