//! Event-driven reconnecting client link with exponential backoff and zero
//! idle wakeups.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;

use super::connector::{ConnectOutcome, Connector, SessionClient};
use crate::wire::Protocol;

/// Backoff and write-timeout settings for [`ReconnectingLink`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkConfig {
    /// Initial delay after a connection failure or disconnect. 100 ms.
    pub initial_backoff: Duration,
    /// Maximum delay between reconnect attempts. 2 s.
    pub max_backoff: Duration,
    /// Write timeout per outbound frame. 5 s.
    pub write_timeout: Duration,
}

impl Default for LinkConfig {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_secs(2),
            write_timeout: Duration::from_secs(5),
        }
    }
}

/// Events delivered from [`ReconnectingLink`] to the consumer callback.
#[derive(Debug)]
pub enum LinkEvent<W, S> {
    /// Connected and welcomed; stale queued outbound messages have been
    /// cleared before this event is delivered.
    Connected(W),
    /// Decoded server message.
    Message(S),
    /// A newer-protocol daemon is running; the link backs off without
    /// replacing it.
    DaemonNewer {
        /// Protocol spoken by the running daemon.
        daemon_protocol: Protocol,
    },
    /// The connection was lost or could not be established; the link will
    /// reconnect after backoff.
    Lost(String),
}

enum Outbound<C> {
    Send(C),
    Stop,
    CloseLink,
}

/// Cloneable handle for sending client messages over a [`ReconnectingLink`].
#[derive(Debug)]
pub struct LinkHandle<C> {
    tx: Sender<Outbound<C>>,
}

impl<C> Clone for LinkHandle<C> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
        }
    }
}

impl<C> LinkHandle<C> {
    /// Queues a client message for transmission. Messages queued while
    /// disconnected are dropped on reconnect so stale requests are not
    /// replayed.
    pub fn send(&self, message: C) -> bool {
        self.tx.send(Outbound::Send(message)).is_ok()
    }

    /// Stops the background reconnect loop cleanly.
    pub fn close(&self) {
        let _ = self.tx.send(Outbound::CloseLink);
    }
}

/// Background persistent link that keeps a [`SessionClient`] connected with
/// exponential backoff and zero timed polling while connected.
#[derive(Debug)]
pub struct ReconnectingLink;

impl ReconnectingLink {
    /// Spawns the background link thread.
    ///
    /// - `make_meta` produces the [`crate::Hello::meta`] for each connect or
    ///   reconnect attempt.
    /// - `stop_older` is called when an older-protocol daemon refuses the
    ///   client (return `true` if you sent its shutdown frame).
    /// - `deliver` receives every [`LinkEvent`]; returning `false` exits the
    ///   link cleanly.
    pub fn start<M, W, C, S>(
        connector: Connector,
        config: LinkConfig,
        mut make_meta: impl FnMut() -> M + Send + 'static,
        mut stop_older: impl FnMut(&mut SessionClient, Protocol) -> bool + Send + 'static,
        mut deliver: impl FnMut(LinkEvent<W, S>) -> bool + Send + 'static,
    ) -> LinkHandle<C>
    where
        M: Serialize,
        W: DeserializeOwned,
        C: Serialize + Send + 'static,
        S: DeserializeOwned,
    {
        let (tx, rx) = mpsc::channel::<Outbound<C>>();
        let control_tx = tx.clone();
        let outbox = Mutex::new(rx);
        thread::spawn(move || {
            let mut wait = config.initial_backoff;
            loop {
                if drain_and_check_closed(&outbox) {
                    return;
                }
                let meta = make_meta();
                let lost_reason = match connector.connect::<M, W>(&meta, &mut stop_older) {
                    Ok(ConnectOutcome::Welcomed { client, welcome }) => {
                        wait = config.initial_backoff;
                        if drain_and_check_closed(&outbox) {
                            client.shutdown();
                            return;
                        }
                        if !deliver(LinkEvent::Connected(welcome)) {
                            client.shutdown();
                            return;
                        }
                        match pump(
                            client,
                            &control_tx,
                            &outbox,
                            config.write_timeout,
                            &mut deliver,
                        ) {
                            PumpEnd::Stop => return,
                            PumpEnd::Lost(reason) => reason,
                        }
                    }
                    Ok(ConnectOutcome::DaemonNewer { daemon_protocol }) => {
                        if !deliver(LinkEvent::DaemonNewer { daemon_protocol }) {
                            return;
                        }
                        format!("daemon runs newer protocol {daemon_protocol}")
                    }
                    Ok(ConnectOutcome::DaemonOlder { daemon_protocol }) => {
                        format!("daemon runs older protocol {daemon_protocol}")
                    }
                    Ok(ConnectOutcome::Refused) => "daemon refused the connection".to_owned(),
                    Err(error) => error.to_string(),
                };
                if !deliver(LinkEvent::Lost(lost_reason)) {
                    return;
                }
                thread::sleep(wait);
                wait = wait.saturating_mul(2).min(config.max_backoff);
            }
        });
        LinkHandle { tx }
    }
}

enum PumpEnd {
    Stop,
    Lost(String),
}

fn drain_and_check_closed<C>(outbox: &Mutex<Receiver<Outbound<C>>>) -> bool {
    let rx = outbox.lock().unwrap_or_else(PoisonError::into_inner);
    let mut closed = false;
    while let Ok(item) = rx.try_recv() {
        if matches!(item, Outbound::CloseLink) {
            closed = true;
        }
    }
    closed
}

fn pump<W, C, S>(
    mut reader: SessionClient,
    stopper: &Sender<Outbound<C>>,
    outbox: &Mutex<Receiver<Outbound<C>>>,
    write_timeout: Duration,
    deliver: &mut impl FnMut(LinkEvent<W, S>) -> bool,
) -> PumpEnd
where
    C: Serialize + Send,
    S: DeserializeOwned,
{
    let Ok(mut writer) = reader.try_clone() else {
        return PumpEnd::Lost("failed to clone socket stream".to_owned());
    };
    let close_requested = Mutex::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            let rx = outbox.lock().unwrap_or_else(PoisonError::into_inner);
            while let Ok(item) = rx.recv() {
                match item {
                    Outbound::Send(message) => {
                        if writer.send(&message, Some(write_timeout)).is_err() {
                            writer.shutdown();
                            break;
                        }
                    }
                    Outbound::Stop => break,
                    Outbound::CloseLink => {
                        *close_requested
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner) = true;
                        writer.shutdown();
                        break;
                    }
                }
            }
        });
        let end = loop {
            match reader.recv::<S>(None) {
                Ok(message) => {
                    if !deliver(LinkEvent::Message(message)) {
                        break PumpEnd::Stop;
                    }
                }
                Err(error) => break PumpEnd::Lost(error.to_string()),
            }
        };
        reader.shutdown();
        let _ = stopper.send(Outbound::Stop);
        end
    });
    if *close_requested
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
    {
        PumpEnd::Stop
    } else {
        PumpEnd::Lost("connection closed".to_owned())
    }
}
