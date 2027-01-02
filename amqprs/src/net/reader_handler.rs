use amqp_serde::types::{AmqpChannelId, ShortUint};
use tokio::{
    sync::{
        broadcast,
        mpsc::{Receiver, Sender},
    },
    task::yield_now,
    time,
};
#[cfg(feature = "traces")]
use tracing::{debug, error, info, trace, warn};

use crate::{
    api::{callbacks::ConnectionCallback, connection::Connection},
    frame::{CloseOk, Frame, DEFAULT_CONN_CHANNEL},
};

use super::{
    channel_manager::ChannelManager, BufIoReader, ConnManagementCommand, Error, OutgoingMessage,
};

/////////////////////////////////////////////////////////////////////////////

/// After two missed heartbeats, the peer is considered to be unreachable according to [spec](https://www.rabbitmq.com/docs/heartbeats#heartbeats-interval)
const MAX_HEARTBEAT_MISS: u64 = 2;

pub(crate) struct ReaderHandler {
    stream: BufIoReader,

    /// AMQ connection
    amqp_connection: Connection,

    /// sender half to forward outgoing message to `WriterHandler`
    outgoing_tx: Sender<OutgoingMessage>,

    /// receiver half to receive management command from AMQ Connection/Channel
    conn_mgmt_rx: Receiver<ConnManagementCommand>,

    /// AMQP protocol layer callbacks
    callback: Option<Box<dyn ConnectionCallback + Send + 'static>>,

    channel_manager: ChannelManager,

    /// Notify WriterHandler to shutdown.
    /// If reader handler exit first, it will notify writer handler to shutdown.
    /// The reader also watches closure of the writer's outgoing receiver. A writer
    /// exit does not necessarily produce EOF on the reader's socket half.
    ///
    /// send `true` if due to network I/O failure
    /// send `false` if other reasons
    shutdown_notifier: broadcast::Sender<bool>,
}

impl ReaderHandler {
    pub fn new(
        stream: BufIoReader,
        amqp_connection: Connection,
        outgoing_tx: Sender<OutgoingMessage>,
        conn_mgmt_rx: Receiver<ConnManagementCommand>,
        channel_max: ShortUint,
        shutdown_notifier: broadcast::Sender<bool>,
    ) -> Self {
        Self {
            stream,
            amqp_connection,
            outgoing_tx,
            conn_mgmt_rx,
            callback: None,
            channel_manager: ChannelManager::new(channel_max),
            shutdown_notifier,
        }
    }

    /// If OK, user can continue to handle frame
    /// If NOK, user should stop consuming frame
    /// TODO: implement as Iterator, then user do not need to care about the error
    async fn handle_frame(&mut self, channel_id: AmqpChannelId, frame: Frame) -> Result<(), Error> {
        // handle only connection level frame,
        // channel level frames are forwarded to corresponding channel dispatcher
        match frame {
            // any received frame can be considered as heartbeat
            // nothing to handle with heartbeat frame.
            Frame::HeartBeat(_) => {
                #[cfg(feature = "traces")]
                debug!("received heartbeat on connection {}", self.amqp_connection);
                Ok(())
            }

            // Method frames for synchronous response
            Frame::OpenChannelOk(method_header, open_channel_ok) => {
                let responder = self
                    .channel_manager
                    .remove_responder(&channel_id, method_header)
                    .expect("responder must be registered");

                responder
                    .send(open_channel_ok.into_frame())
                    .map_err(|err_frame| {
                        Error::SyncChannel(format!(
                            "failed to forward {} to connection {}",
                            err_frame, self.amqp_connection
                        ))
                    })
            }
            Frame::CloseOk(method_header, close_ok) => {
                self.amqp_connection.set_is_open(false);

                match self
                    .channel_manager
                    .remove_responder(&channel_id, method_header)
                {
                    Some(responder) => responder
                        .send(close_ok.into_frame())
                        .map_err(|response| Error::SyncChannel(response.to_string()))?,
                    None => {
                        #[cfg(feature = "traces")]
                        warn!(
                            "CloseOk responder not found, probably connection {} has dropped",
                            self.amqp_connection
                        );
                    }
                }

                #[cfg(feature = "traces")]
                info!("close connection {} OK", self.amqp_connection);

                // Try to yield for last sent message to be scheduled.
                yield_now().await;
                Ok(())
            }

            // Method frames of asynchronous request
            // Server request to close connection
            Frame::Close(_, close) => {
                if let Some(ref mut callback) = self.callback {
                    if let Err(err) = callback.close(&self.amqp_connection, close).await {
                        #[cfg(feature = "traces")]
                        error!(
                            "close callback error on connection {}, cause: {}",
                            self.amqp_connection, err
                        );
                        return Err(Error::Callback);
                    }
                } else {
                    #[cfg(feature = "traces")]
                    error!(
                        "callback not registered on connection {}",
                        self.amqp_connection
                    );
                }
                // respond to server if no callback registered or callback succeed
                self.amqp_connection.set_is_open(false);
                self.outgoing_tx
                    .send((DEFAULT_CONN_CHANNEL, CloseOk.into_frame()))
                    .await?;
                #[cfg(feature = "traces")]
                info!(
                    "server requests to shutdown connection {}",
                    self.amqp_connection
                );

                // Try to yield for last sent message to be scheduled.
                yield_now().await;
                Ok(())
            }

            Frame::Blocked(_, blocked) => {
                if let Some(ref mut callback) = self.callback {
                    callback
                        .blocked(&self.amqp_connection, blocked.reason.into())
                        .await;
                } else {
                    #[cfg(feature = "traces")]
                    error!(
                        "callback not registered on connection {}",
                        self.amqp_connection
                    );
                }
                Ok(())
            }
            Frame::Unblocked(_, _unblocked) => {
                if let Some(ref mut callback) = self.callback {
                    callback.unblocked(&self.amqp_connection).await;
                } else {
                    #[cfg(feature = "traces")]
                    error!(
                        "callback not registered on connection {}",
                        self.amqp_connection
                    );
                }
                Ok(())
            }
            Frame::UpdateSecretOk(method_header, update_secret_ok) => {
                let responder = self
                    .channel_manager
                    .remove_responder(&channel_id, method_header)
                    .expect("responder must be registered");
                responder
                    .send(update_secret_ok.into_frame())
                    .map_err(|err_frame| {
                        Error::SyncChannel(format!(
                            "failed to forward {} to connection {}",
                            err_frame, self.amqp_connection
                        ))
                    })
            }
            // dispatch other frames to channel dispatcher
            _ => {
                let dispatcher = self.channel_manager.get_dispatcher(&channel_id);
                match dispatcher {
                    Some(dispatcher) => {
                        dispatcher.send(frame)?;
                        Ok(())
                    }
                    None => {
                        unreachable!(
                            "dispatcher must be registered for channel {} of {}",
                            channel_id, self.amqp_connection,
                        );
                    }
                }
            }
        }
    }

    fn handle_conn_mgmt_command(&mut self, command: ConnManagementCommand) {
        match command {
            ConnManagementCommand::RegisterChannelResource(cmd) => {
                let id = self
                    .channel_manager
                    .insert_resource(cmd.channel_id, cmd.resource);
                cmd.acker
                    .send(id)
                    .expect("ack to command RegisterChannelResource must succeed");
                #[cfg(feature = "traces")]
                debug!(
                    "register channel resource on connection {}",
                    self.amqp_connection
                );
            }
            ConnManagementCommand::DeregisterChannelResource(channel_id) => {
                self.channel_manager.remove_resource(&channel_id);
                #[cfg(feature = "traces")]
                debug!(
                    "deregister channel {} from connection {}",
                    channel_id, self.amqp_connection
                );
            }
            ConnManagementCommand::RegisterResponder(cmd) => {
                self.channel_manager.insert_responder(
                    &cmd.channel_id,
                    cmd.method_header,
                    cmd.responder,
                );
                // The API caller may cancel while registration is queued.
                let _ = cmd.acker.send(());
            }
            ConnManagementCommand::RegisterConnectionCallback(cmd) => {
                self.callback.replace(cmd.callback);
                #[cfg(feature = "traces")]
                debug!("callback registered on connection {}", self.amqp_connection);
            }
        }
    }

    async fn dispatch_received_frame(
        &mut self,
        channel_id: AmqpChannelId,
        frame: Frame,
    ) -> Result<bool, Error> {
        let connection_method = channel_id == DEFAULT_CONN_CHANNEL
            && matches!(&frame, Frame::Close(..) | Frame::CloseOk(..));
        // Closing stops ordinary dispatch, not socket reads.
        // In particular, a new notification callback must not
        // prevent the close handshake from making progress.
        if !self.amqp_connection.is_open() && !connection_method {
            return Ok(false);
        }
        let connection_closed = channel_id == DEFAULT_CONN_CHANNEL
            && match &frame {
                Frame::CloseOk(..) => true,
                // Crossed Close requests still need the peer's
                // CloseOk for our own registered handshake.
                Frame::Close(..) => !self
                    .channel_manager
                    .has_responder(&DEFAULT_CONN_CHANNEL, CloseOk::header()),
                _ => false,
            };
        self.handle_frame(channel_id, frame).await?;
        Ok(connection_closed)
    }

    pub async fn run_until_shutdown(mut self, heartbeat: ShortUint) {
        /// Maximum already-buffered frames drained per select wakeup before yielding to select!.
        const MAX_BUFFERED_FRAMES_PER_POLL: usize = 64;

        // max interval to consider heartbeat is timeout
        let max_interval = time::Duration::from_secs(u64::from(heartbeat));
        let heartbeat_sleep = time::sleep(max_interval);
        tokio::pin!(heartbeat_sleep);
        let mut is_network_failure = false;
        let mut heartbeat_miss = 0;
        loop {
            tokio::select! {
                biased;

                // The writer owns the only outgoing receiver. Its loss is an
                // I/O failure even if the peer keeps this read direction open.
                _ = self.outgoing_tx.closed() => {
                    is_network_failure = true;
                    break;
                }

                command = self.conn_mgmt_rx.recv() => {
                    let command = match command {
                        None => {
                            // should never happen because `ReadHandler` holds
                            // a `Connection` itself
                            unreachable!("connection command channel is closed, {}", self.amqp_connection)
                        },
                        Some(v) => v,
                    };
                    self.handle_conn_mgmt_command(command);
                }
                res = self.stream.read_frame() => {
                    heartbeat_miss = 0;

                    match res {
                        Ok((channel_id, frame)) => {
                            match self.dispatch_received_frame(channel_id, frame).await {
                                Ok(true) => {
                                    #[cfg(feature="traces")]
                                    info!("connection {} is closed, shutting down socket I/O handlers", self.amqp_connection);
                                    break;
                                }
                                Ok(false) => {}
                                Err(_err) => {
                                    is_network_failure = true;
                                    #[cfg(feature="traces")]
                                    error!("socket will be closed due to error of handling frame, cause: {}", _err);
                                    break;
                                }
                            }

                            // Drain additional frames already buffered from the socket without
                            // re-entering select! or refreshing the heartbeat timer per frame.
                            let mut should_break = false;
                            for _ in 0..MAX_BUFFERED_FRAMES_PER_POLL {
                                if self.outgoing_tx.is_closed() {
                                    is_network_failure = true;
                                    should_break = true;
                                    break;
                                }
                                while let Ok(cmd) = self.conn_mgmt_rx.try_recv() {
                                    self.handle_conn_mgmt_command(cmd);
                                }
                                match self.stream.try_decode_buffered() {
                                    Ok(Some((next_ch, next_frame))) => {
                                        match self.dispatch_received_frame(next_ch, next_frame).await {
                                            Ok(true) => {
                                                #[cfg(feature="traces")]
                                                info!("connection {} is closed, shutting down socket I/O handlers", self.amqp_connection);
                                                should_break = true;
                                                break;
                                            }
                                            Ok(false) => {}
                                            Err(_err) => {
                                                is_network_failure = true;
                                                #[cfg(feature="traces")]
                                                error!("socket will be closed due to error of handling frame, cause: {}", _err);
                                                should_break = true;
                                                break;
                                            }
                                        }
                                    }
                                    Ok(None) => break,
                                    Err(_err) => {
                                        is_network_failure = true;
                                        #[cfg(feature="traces")]
                                        error!("socket will be closed due to failure of reading frame, cause: {}", _err);
                                        should_break = true;
                                        break;
                                    }
                                }
                            }
                            if should_break {
                                break;
                            }
                            // any frame can be considered as heartbeat
                            let expiration = time::Instant::now() + max_interval;
                            heartbeat_sleep.as_mut().reset(expiration);
                            #[cfg(feature="traces")]
                            trace!("server heartbeat deadline is updated to {:?}", expiration);
                        },
                        Err(_err) => {
                            // notify network failure
                            is_network_failure = true;
                            #[cfg(feature="traces")]
                            error!("socket will be closed due to failure of reading frame, cause: {}", _err);
                            break;
                        },
                    }
                }
                _ = &mut heartbeat_sleep => {
                    let expiration = time::Instant::now() + max_interval;
                    heartbeat_sleep.as_mut().reset(expiration);

                    // should call self.io_failure_notify.notify_one();?
                    #[cfg(feature="traces")]
                    warn!("missing heartbeat from server for {}: {heartbeat_miss}/{MAX_HEARTBEAT_MISS}", self.amqp_connection);
                    heartbeat_miss += 1;
                    if heartbeat_miss >= MAX_HEARTBEAT_MISS {
                        #[cfg(feature="traces")]
                        error!("heartbeat was missed `{heartbeat_miss}` times in a row, closing connection");
                        // Shutdown connection due to heartbeat timeout
                        is_network_failure = true;
                        break;
                    }
                }
                else => {
                    break;
                }
            }
        }
        self.amqp_connection.set_is_open(false);
        if self.shutdown_notifier.send(is_network_failure).is_err() {
            #[cfg(feature = "traces")]
            error!("failed to notify shutdown for {}", self.amqp_connection);
        }
        // `self` will drop, so the `self.shutdown_notifier`
        // all tasks which have `subscribed` to `shutdown_notifier` will be notified
    }
}
