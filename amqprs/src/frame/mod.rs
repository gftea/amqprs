use amqp_serde::{
    from_bytes,
    types::{AmqpChannelId, Octect},
};

use serde::Serialize;
use std::fmt;

////////////////////////////////////////////////////////////////////////
// macros should appear before module declaration
#[macro_use]
mod helpers {
    // common interfaces of each method type
    macro_rules! impl_method_frame {
        ($name:ident, $class_id:literal, $method_id:literal) => {
            impl $name {
                pub(crate) fn header() -> &'static MethodHeader {
                    static __METHOD_HEADER: MethodHeader = MethodHeader::new($class_id, $method_id);
                    &__METHOD_HEADER
                }
                pub(crate) fn into_frame(self) -> Frame {
                    Frame::$name(Self::header(), self)
                }
            }
        };
    }

    macro_rules! impl_frame {
        ($($class_id:literal => $($method_id:literal : $method:ident),+);+) => {
            /// function to decode method frame
            fn decode_method_frame(header: MethodHeader, content: &[u8]) -> Result<Frame, Error> {
                match header.class_id() {
                    $($class_id => {
                        match header.method_id() {
                            $($method_id => Ok(from_bytes::<$method>(content)?.into_frame()),)+
                            _ => unimplemented!("unknown method id"),
                        }
                    })+
                    _ => unimplemented!("unknown class id"),
                }
            }

            // common interfaces of each method type
            $($(impl_method_frame!{$method, $class_id, $method_id})+)+

            /// `Frame` enum to generailize various frames.
            /// To avoid generic type parameter for new type depends on `Frame`.
            /// Only wrap the frame payload in enum variant, excluding the `FrameHeader` and FRAME_END byte
            /// The `Frame` type only need to implement Serialize, because when decoding a `Frame`,
            /// `FrameHeader`, its payload, and `FRAME_END` bytes are desrialized separately
            #[derive(Debug, Serialize)]
            #[serde(untagged)]
            pub enum Frame {
                /// method frame payload = method header + method
                $($($method(&'static MethodHeader, $method),)+)+

                HeartBeat(HeartBeat),
                ContentHeader(Box<ContentHeader>),
                ContentBody(ContentBody),
                // speical frame combination for publish
                PublishCombo(Publish, Box<ContentHeader>, ContentBody),
            }
        };
    }
}
///////////////////////////////////////////////////////////
mod constants;
mod content_body;
mod content_header;
mod error;
mod heartbeat;
mod method;
mod protocol_header;

pub use constants::*;
pub use content_body::*;
pub use content_header::*;
pub use error::*;
pub use heartbeat::*;
pub use method::*;
pub use protocol_header::*;

/////////////////////////////////////////////////////////////////
impl_frame! {
    // == Connection ==
    10 =>   10: Start,
            11: StartOk,
            20: Secure,
            21: SecureOk,
            30: Tune,
            31: TuneOk,
            40: Open,
            41: OpenOk,
            50: Close,
            51: CloseOk,
            60: Blocked,
            61: Unblocked,
            70: UpdateSecret,
            71: UpdateSecretOk;
    // == Channel ==
    20 =>   10: OpenChannel,
            11: OpenChannelOk,
            20: Flow,
            21: FlowOk,
            40: CloseChannel,
            41: CloseChannelOk;
    // == Access == Deprecated: https://www.rabbitmq.com/spec-differences.html
    // 30 =>   10: Request,
    //         11: RequestOk;
    // == Exchange ==
    40 =>   10: Declare,
            11: DeclareOk,
            20: Delete,
            21: DeleteOk,
            30: Bind,
            31: BindOk,
            40: Unbind,
            51: UnbindOk;
    // == Queue ==
    50 =>   10: DeclareQueue,
            11: DeclareQueueOk,
            20: BindQueue,
            21: BindQueueOk,
            30: PurgeQueue,
            31: PurgeQueueOk,
            40: DeleteQueue,
            41: DeleteQueueOk,
            50: UnbindQueue,
            51: UnbindQueueOk;
    // == Basic ==
    60 =>   10: Qos,
            11: QosOk,
            20: Consume,
            21: ConsumeOk,
            30: Cancel,
            31: CancelOk,
            40: Publish,
            50: Return,
            60: Deliver,
            70: Get,
            71: GetOk,
            72: GetEmpty,
            80: Ack,
            90: Reject,
            // 100: RecoverAsync, // Deprecated
            110: Recover,
            111: RecoverOk,
            120: Nack;
    // == Confirm ==
    85 =>   10: Select,
            11: SelectOk;
    // == Transaction ==
    90 =>   10: TxSelect,
            11: TxSelectOk,
            20: TxCommit,
            21: TxCommitOk,
            30: TxRollback,
            31: TxRollbackOk
}

//////////////////////////////////////////////////////////////////////

impl fmt::Display for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self)
    }
}

impl Frame {
    pub fn get_frame_type(&self) -> Octect {
        match self {
            Frame::HeartBeat(_) => FRAME_HEARTBEAT,
            Frame::ContentHeader(_) => FRAME_CONTENT_HEADER,
            Frame::ContentBody(_) => FRAME_CONTENT_BODY,
            _ => FRAME_METHOD,
        }
    }

    /// To support channels multiplex on one connection, need to populate the channel id
    /// to support update of read buffer cursor, and the number of bytes are read
    /// Returns:
    ///     (num of bytes read, channel id, decoded frame)
    pub fn decode(buf: &[u8]) -> Result<Option<(usize, AmqpChannelId, Frame)>, Error> {
        // check frame header, 7 octects
        if buf.len() < FRAME_HEADER_SIZE {
            return Ok(None);
        }

        let frame_type = buf[0];
        let channel = u16::from_be_bytes([buf[1], buf[2]]);
        let payload_size = u32::from_be_bytes([buf[3], buf[4], buf[5], buf[6]]) as usize;

        // check full frame is received payload_size + 8 octects
        let total_size = payload_size + FRAME_HEADER_SIZE + 1;
        if total_size > buf.len() {
            return Ok(None);
        }
        // check frame end
        if buf[total_size - 1] != FRAME_END {
            return Err(Error::Corrupted);
        }

        let payload = &buf[FRAME_HEADER_SIZE..total_size - 1];

        // parse frame payload
        match frame_type {
            FRAME_METHOD => {
                if payload.len() < 4 {
                    return Err(amqp_serde::Error::Eof.into());
                }
                let header = MethodHeader::new(
                    u16::from_be_bytes([payload[0], payload[1]]),
                    u16::from_be_bytes([payload[2], payload[3]]),
                );
                let frame = decode_method_frame(header, &payload[4..])?;

                Ok(Some((total_size, channel, frame)))
            }
            FRAME_HEARTBEAT => Ok(Some((total_size, channel, Frame::HeartBeat(HeartBeat)))),
            FRAME_CONTENT_HEADER => {
                if payload.len() < 12 {
                    return Err(amqp_serde::Error::Eof.into());
                }
                let header_common = ContentHeaderCommon {
                    class: u16::from_be_bytes([payload[0], payload[1]]),
                    weight: u16::from_be_bytes([payload[2], payload[3]]),
                    body_size: u64::from_be_bytes([
                        payload[4],
                        payload[5],
                        payload[6],
                        payload[7],
                        payload[8],
                        payload[9],
                        payload[10],
                        payload[11],
                    ]),
                };

                let basic_properties: BasicProperties = from_bytes(&payload[12..])?;

                Ok(Some((
                    total_size,
                    channel,
                    Frame::ContentHeader(Box::new(ContentHeader::new(
                        header_common,
                        basic_properties,
                    ))),
                )))
            }
            FRAME_CONTENT_BODY => Ok(Some((
                total_size,
                channel,
                Frame::ContentBody(ContentBody::new(payload.to_vec())),
            ))),
            _ => Err(Error::Corrupted),
        }
    }
}

/////////////////////////////////////////////////////////////////////////////
#[cfg(test)]
mod tests {
    use super::*;
    use amqp_serde::to_bytes;

    fn wrap_frame(frame_type: u8, channel: u16, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(FRAME_HEADER_SIZE + payload.len() + 1);
        out.push(frame_type);
        out.extend_from_slice(&channel.to_be_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(payload);
        out.push(FRAME_END);
        out
    }

    #[test]
    fn test_frame_decode_variants_and_errors() {
        // Incomplete header (< 7 bytes) -> Ok(None)
        assert!(Frame::decode(&[1, 0, 1, 0, 0, 0]).unwrap().is_none());

        // Incomplete payload -> Ok(None)
        assert!(Frame::decode(&[3, 0, 1, 0, 0, 0, 4, 1, 2])
            .unwrap()
            .is_none());

        // Bad FRAME_END -> Err(Corrupted)
        let mut bad_end = wrap_frame(FRAME_HEARTBEAT, 0, &[]);
        *bad_end.last_mut().unwrap() = 0x00;
        assert!(matches!(Frame::decode(&bad_end), Err(Error::Corrupted)));

        // Unknown frame type -> Err(Corrupted)
        let bad_type = wrap_frame(99, 0, &[]);
        assert!(matches!(Frame::decode(&bad_type), Err(Error::Corrupted)));

        // Method frame payload < 4 bytes -> Err(SerdeError(_))
        let short_method = wrap_frame(FRAME_METHOD, 1, &[0, 60]);
        assert!(matches!(
            Frame::decode(&short_method),
            Err(Error::SerdeError(_))
        ));

        // ContentHeader payload < 12 bytes -> Err(SerdeError(_))
        let short_header = wrap_frame(FRAME_CONTENT_HEADER, 1, &[0; 11]);
        assert!(matches!(
            Frame::decode(&short_header),
            Err(Error::SerdeError(_))
        ));

        // Valid HeartBeat
        let hb = wrap_frame(FRAME_HEARTBEAT, 0, &[]);
        let (n, ch, f) = Frame::decode(&hb).unwrap().unwrap();
        assert_eq!((n, ch), (8, 0));
        assert!(matches!(f, Frame::HeartBeat(_)));

        // Valid Method (Basic.Ack: class 60, method 80, delivery_tag 9, multiple true)
        let mut ack_payload = vec![0, 60, 0, 80];
        ack_payload.extend_from_slice(&9u64.to_be_bytes());
        ack_payload.push(1);
        let ack_wire = wrap_frame(FRAME_METHOD, 7, &ack_payload);
        let (n, ch, f) = Frame::decode(&ack_wire).unwrap().unwrap();
        assert_eq!((n, ch), (ack_wire.len(), 7));
        match f {
            Frame::Ack(_, ack) => {
                assert_eq!(ack.delivery_tag(), 9);
                assert!(ack.mutiple());
            }
            other => panic!("expected Ack, got {other}"),
        }

        // Valid ContentHeader (default BasicProperties)
        let hdr_payload = to_bytes(&ContentHeader::new(
            ContentHeaderCommon {
                class: 60,
                weight: 0,
                body_size: 1234,
            },
            BasicProperties::default(),
        ))
        .unwrap();
        let hdr_wire = wrap_frame(FRAME_CONTENT_HEADER, 3, &hdr_payload);
        let (n, ch, f) = Frame::decode(&hdr_wire).unwrap().unwrap();
        assert_eq!((n, ch), (hdr_wire.len(), 3));
        match f {
            Frame::ContentHeader(h) => {
                assert_eq!(h.common.class, 60);
                assert_eq!(h.common.weight, 0);
                assert_eq!(h.common.body_size, 1234);
                assert!(h.basic_properties.content_type().is_none());
            }
            other => panic!("expected ContentHeader, got {other}"),
        }

        // Valid ContentBody
        let body_wire = wrap_frame(FRAME_CONTENT_BODY, 3, b"hello");
        let (n, ch, f) = Frame::decode(&body_wire).unwrap().unwrap();
        assert_eq!((n, ch), (body_wire.len(), 3));
        match f {
            Frame::ContentBody(b) => assert_eq!(b.inner, b"hello"),
            other => panic!("expected ContentBody, got {other}"),
        }
    }
}
