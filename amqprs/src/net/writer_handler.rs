use amqp_serde::types::ShortUint;
use tokio::{
    sync::{broadcast, mpsc},
    task::yield_now,
    time,
};
#[cfg(feature = "traces")]
use tracing::{debug, error, info, trace};

use crate::{
    connection::Connection,
    frame::{Frame, HeartBeat, DEFAULT_CONN_CHANNEL},
};

use super::{BufIoWriter, OutgoingMessage};

pub(crate) struct WriterHandler {
    stream: BufIoWriter,
    /// receiver half to forward outgoing messages from AMQ connection/channel to server
    outgoing_rx: mpsc::Receiver<OutgoingMessage>,
    /// listener of shutdown signal
    shutdown: broadcast::Receiver<bool>,
    /// connection
    amqp_connection: Connection,
}

/// Maximum buffered bytes coalesced from ready outgoing frames before flushing to the socket.
const WRITE_COALESCE_LIMIT: usize = 64 * 1024;

impl WriterHandler {
    pub fn new(
        stream: BufIoWriter,
        outgoing_rx: mpsc::Receiver<OutgoingMessage>,
        shutdown: broadcast::Receiver<bool>,
        amqp_connection: Connection,
    ) -> Self {
        Self {
            stream,
            outgoing_rx,
            shutdown,
            amqp_connection,
        }
    }

    pub async fn run_until_shutdown(mut self, heartbeat: ShortUint) {
        // to take in acount network delay and congestion
        // heartbeat should be sent at a interval of timeout / 2
        let interval = time::Duration::from_secs(u64::from(heartbeat / 2));
        let frame_max = self.amqp_connection.frame_max();
        let heartbeat_sleep = time::sleep(interval);
        tokio::pin!(heartbeat_sleep);

        loop {
            tokio::select! {
                biased;

                channel_frame = self.outgoing_rx.recv() => {
                    let (channel_id, frame) = match channel_frame {
                        None => break,
                        Some(v) => v,
                    };
                    if let Err(_err) = self.stream.encode_frame(channel_id, frame, frame_max) {
                        #[cfg(feature = "traces")]
                        error!("failed to encode frame over connection {}, cause: {}", self.amqp_connection, _err);
                        break;
                    }
                    // Coalesce immediately available frames up to WRITE_COALESCE_LIMIT
                    // without blocking when only a single frame is queued.
                    let mut encode_failed = false;
                    while self.stream.buffered_len() < WRITE_COALESCE_LIMIT {
                        match self.outgoing_rx.try_recv() {
                            Ok((next_channel, next_frame)) => {
                                if let Err(_err) = self.stream.encode_frame(next_channel, next_frame, frame_max) {
                                    #[cfg(feature = "traces")]
                                    error!("failed to encode frame over connection {}, cause: {}", self.amqp_connection, _err);
                                    encode_failed = true;
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    if encode_failed {
                        break;
                    }
                    if let Err(_err) = self.stream.flush().await {
                        #[cfg(feature = "traces")]
                        error!("failed to send frame over connection {}, cause: {}", self.amqp_connection, _err);
                        break;
                    }
                    let expiration = time::Instant::now() + interval;
                    heartbeat_sleep.as_mut().reset(expiration);
                    #[cfg(feature = "traces")]
                    trace!("connection {} heartbeat deadline is updated to {:?}", self.amqp_connection, expiration);
                }
                _ = &mut heartbeat_sleep => {
                    let expiration = time::Instant::now() + interval;
                    heartbeat_sleep.as_mut().reset(expiration);

                    if let Err(_err) = self.stream.write_frame(DEFAULT_CONN_CHANNEL, Frame::HeartBeat(HeartBeat), frame_max).await {
                        #[cfg(feature = "traces")]
                        error!("failed to send heartbeat over connection {}, cause: {}", self.amqp_connection, _err);
                        break;
                    }
                    #[cfg(feature = "traces")]
                    debug!("sent heartbeat over connection {}", self.amqp_connection,);
                }
                _ = self.shutdown.recv() => {
                    #[cfg(feature = "traces")]
                    info!("received shutdown notification for connection {}", self.amqp_connection);
                    // try to give last chance for last message.
                    yield_now().await;
                    break;
                }
                else => {
                    break;
                }
            }
        }
        self.amqp_connection.set_is_open(false);

        if let Err(_err) = self.stream.close().await {
            #[cfg(feature = "traces")]
            error!(
                "failed to close i/o writer of connection {}, cause: {}",
                self.amqp_connection, _err
            );
        }
    }
}
