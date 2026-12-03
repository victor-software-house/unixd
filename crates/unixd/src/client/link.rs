//! Event-driven reconnecting client link with interruptible backoff, clean
//! `PumpEnd` termination, and owned background thread join support.

use std::fmt;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde::de::DeserializeOwned;
use unixd_protocol::{FrameCodec, NdjsonCodec, Protocol};

use super::connector::{ConnectOutcome, Connector, SessionClient};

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
    Connected {
        /// Negotiated protocol version.
        protocol: Protocol,
        /// Application welcome payload.
        welcome: W,
    },
    /// Decoded server message.
    Message(S),
    /// A newer-protocol daemon is running; the link backs off without
    /// replacing it.
    DaemonNewer {
        /// Minimum protocol spoken by the running daemon.
        min: Protocol,
        /// Maximum protocol spoken by the running daemon.
        max: Protocol,
    },
    /// The connection was lost or could not be established; the link will
    /// reconnect after backoff.
    Lost(String),
}

enum Outbound<C> {
    Send(C),
    StopPump,
    CloseLink,
}

/// Cloneable handle for sending client messages and cleanly stopping or
/// joining a [`ReconnectingLink`].
pub struct LinkHandle<C> {
    tx: Sender<Outbound<C>>,
    worker: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl<C> Clone for LinkHandle<C> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            worker: Arc::clone(&self.worker),
        }
    }
}

impl<C> fmt::Debug for LinkHandle<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let running = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        f.debug_struct("LinkHandle")
            .field("running", &running)
            .finish_non_exhaustive()
    }
}

impl<C> LinkHandle<C> {
    /// Queues a client message for transmission. Messages queued while
    /// disconnected are dropped on reconnect so stale requests are not
    /// replayed.
    pub fn send(&self, message: C) -> bool {
        self.tx.send(Outbound::Send(message)).is_ok()
    }

    /// Signals the background reconnect loop to stop immediately (waking it
    /// from any backoff wait or active session).
    pub fn close(&self) {
        let _ = self.tx.send(Outbound::CloseLink);
    }

    /// Requests shutdown and waits for the background link thread to exit.
    ///
    /// Safe to call from inside the link's own `deliver` callback: when called
    /// on the worker thread itself, it signals shutdown and returns without
    /// attempting to join itself.
    pub fn close_and_join(&self) {
        self.close();
        let handle = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take_if(|handle| handle.thread().id() != thread::current().id());
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

/// Background persistent link keeping a [`SessionClient`] connected with
/// interruptible exponential backoff and zero idle polling.
#[derive(Debug)]
pub struct ReconnectingLink;

impl ReconnectingLink {
    /// Spawns the background link thread for an NDJSON [`Connector`].
    pub fn start<M, W, C, S>(
        connector: Connector<NdjsonCodec>,
        config: LinkConfig,
        make_meta: impl FnMut() -> M + Send + 'static,
        stop_older: impl FnMut(&mut SessionClient<NdjsonCodec>, Protocol) -> bool + Send + 'static,
        deliver: impl FnMut(LinkEvent<W, S>) -> bool + Send + 'static,
    ) -> LinkHandle<C>
    where
        M: Serialize,
        W: DeserializeOwned,
        C: Serialize + Send + 'static,
        S: DeserializeOwned,
    {
        Self::start_with_codec(connector, config, make_meta, stop_older, deliver)
    }

    /// Spawns the background link thread for a [`Connector`] using any
    /// [`FrameCodec`].
    pub fn start_with_codec<F, M, W, C, S>(
        connector: Connector<F>,
        config: LinkConfig,
        mut make_meta: impl FnMut() -> M + Send + 'static,
        mut stop_older: impl FnMut(&mut SessionClient<F>, Protocol) -> bool + Send + 'static,
        mut deliver: impl FnMut(LinkEvent<W, S>) -> bool + Send + 'static,
    ) -> LinkHandle<C>
    where
        F: FrameCodec,
        M: Serialize,
        W: DeserializeOwned,
        C: Serialize + Send + 'static,
        S: DeserializeOwned,
    {
        let (tx, rx) = mpsc::channel::<Outbound<C>>();
        let control_tx = tx.clone();
        let outbox = Mutex::new(rx);
        let handle = thread::spawn(move || {
            let mut wait = config.initial_backoff;
            loop {
                if drain_and_check_closed(&outbox) {
                    return;
                }
                let meta = make_meta();
                let lost_reason = match connector.connect::<M, W>(&meta, &mut stop_older) {
                    Ok(ConnectOutcome::Welcomed {
                        protocol,
                        client,
                        welcome,
                    }) => {
                        wait = config.initial_backoff;
                        if drain_and_check_closed(&outbox) {
                            client.shutdown();
                            return;
                        }
                        if !deliver(LinkEvent::Connected { protocol, welcome }) {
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
                    Ok(ConnectOutcome::DaemonNewer { min, max }) => {
                        if !deliver(LinkEvent::DaemonNewer { min, max }) {
                            return;
                        }
                        format!("daemon runs newer protocol {min}..={max}")
                    }
                    Ok(ConnectOutcome::DaemonOlder { min, max }) => {
                        format!("daemon runs older protocol {min}..={max}")
                    }
                    Ok(ConnectOutcome::Rejected { code, message }) => {
                        format!("daemon rejected connection ({code}): {message}")
                    }
                    Err(error) => error.to_string(),
                };
                if !deliver(LinkEvent::Lost(lost_reason)) {
                    return;
                }
                if sleep_interruptible(&outbox, wait) {
                    return;
                }
                wait = wait.saturating_mul(2).min(config.max_backoff);
            }
        });
        LinkHandle {
            tx,
            worker: Arc::new(Mutex::new(Some(handle))),
        }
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

/// Waits up to `wait`, discarding queued outbound messages and returning `true`
/// immediately if `CloseLink` arrives or all senders are dropped.
fn sleep_interruptible<C>(outbox: &Mutex<Receiver<Outbound<C>>>, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    let rx = outbox.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        if left.is_zero() {
            return false;
        }
        match rx.recv_timeout(left) {
            Ok(Outbound::CloseLink) | Err(RecvTimeoutError::Disconnected) => return true,
            Ok(Outbound::Send(_) | Outbound::StopPump) => {}
            Err(RecvTimeoutError::Timeout) => return false,
        }
    }
}

fn pump<F, W, C, S>(
    mut reader: SessionClient<F>,
    stopper: &Sender<Outbound<C>>,
    outbox: &Mutex<Receiver<Outbound<C>>>,
    write_timeout: Duration,
    deliver: &mut impl FnMut(LinkEvent<W, S>) -> bool,
) -> PumpEnd
where
    F: FrameCodec,
    C: Serialize + Send,
    S: DeserializeOwned,
{
    let Ok(mut writer) = reader.clone_writer() else {
        return PumpEnd::Lost("failed to clone socket writer".to_owned());
    };
    let close_requested = Mutex::new(false);
    let reader_end = thread::scope(|scope| {
        scope.spawn(|| {
            let rx = outbox.lock().unwrap_or_else(PoisonError::into_inner);
            while let Ok(item) = rx.recv() {
                match item {
                    Outbound::Send(message) => {
                        let deadline = Some(Instant::now() + write_timeout);
                        if writer.write_json(&message, deadline).is_err() {
                            writer.shutdown_both();
                            break;
                        }
                    }
                    Outbound::StopPump => break,
                    Outbound::CloseLink => {
                        *close_requested
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner) = true;
                        writer.shutdown_both();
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
        let _ = stopper.send(Outbound::StopPump);
        end
    });
    if *close_requested
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
    {
        PumpEnd::Stop
    } else {
        reader_end
    }
}
