//! RTMP handshake and native packet source.
//!
//! RTMP media messages are already parsed by `rtmpx`. This adapter maps those
//! tags onto [`crate::source::rtmp::RtmpPacketSource`].

use std::{net::SocketAddr, num::NonZeroUsize, sync::Arc, time::Duration};

use bytes::{Bytes, BytesMut};
use rtmpx::{
    EnhancedCapabilities, EnhancedValidationMode, ValidatedMedia, ValidatedMetadata,
    handshake::{Handshake, HandshakeProgress, HandshakeRole},
    sessions::{ServerEvent, ServerOutput, ServerSession, ServerSessionConfig},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::oneshot,
    task::JoinHandle,
};

use crate::{
    admission::{
        ClientInfo, IngestProtocol, PresentedCredential, PublishGrant, PublishRequest,
        PublishResource,
    },
    domain::{Appender, BoxFuture},
    observe::SourceMeters,
    source::{
        AcceptedPublish, DiscoveryLimits, DiscoveryReport, InputLimits, InputState, Packet,
        PacketSource, PendingPublish, PublishRejection, SourceError, TransportError,
        rtmp::{IngressEvent, IngressReader, IngressSendError, IngressWriter, RtmpPacketSource},
    },
};

/// Malformed Enhanced FLV framing refuses the publisher, always.
///
/// Not an operator setting. A publisher that cannot describe its own media
/// correctly is refused on the same footing as one that fails the handshake;
/// keeping the bytes as opaque instead only defers the failure to a layer with
/// less context, turning a protocol error into a packaging error. This is
/// separate from `[publish]`, which decides *which* codecs are admitted rather
/// than whether the framing is well-formed at all.
const ENHANCED_VALIDATION: EnhancedValidationMode = EnhancedValidationMode::Strict;
/// Bytes requested per socket read. Once a publication is admitted each read
/// gets a fresh, separately charged slab, so no slab outlives its slices.
const READ_SLAB: usize = 16 * 1024;
/// Single-segment messages below this size are copied out of their slab. A
/// retained audio frame or caption would otherwise pin, and be charged for,
/// a whole slab for as long as preroll or a GOP holds it. Larger messages
/// are sliced in place; their worst-case amplification is 4x.
const COMPACT_BELOW: usize = READ_SLAB / 4;

/// Socket deadlines owned by the RTMP transport, independent of protocol state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RtmpTimeouts {
    pub handshake_read: Option<Duration>,
    pub session_read: Option<Duration>,
    pub write: Option<Duration>,
}

/// Resource and memory policy for one RTMP connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RtmpConfig {
    /// Maximum time from accepting the socket until its first publish command.
    pub maximum_publish_wait: Duration,
    /// Network operation timeouts for the session beneath this connection.
    ///
    /// Distinct from [`Self::maximum_publish_wait`], and both are needed: this
    /// bounds how long a single socket operation may produce nothing, while
    /// `maximum_publish_wait` bounds the whole pre-publish phase. A peer that
    /// dribbles one byte per second defeats the first and is caught by the
    /// second.
    pub timeouts: RtmpTimeouts,
    /// Incomplete RTMP messages the chunk deserializer may reassemble.
    pub maximum_reassembly_bytes: NonZeroUsize,
    /// Encoded access units allowed to wait between the session and the source.
    pub maximum_queued_payload_bytes: NonZeroUsize,
    /// Largest RTMP audio or video message accepted from one publisher.
    pub maximum_message_bytes: NonZeroUsize,
    pub input_limits: InputLimits,
    /// How admission requests and hooks name this transport: `rtmp`, or
    /// `rtmps` when this node terminated TLS in front of the handshake.
    pub protocol: IngestProtocol,
}

impl Default for RtmpConfig {
    fn default() -> Self {
        Self {
            maximum_publish_wait: Duration::from_secs(10),
            // Deliberately looser than the former listener's 2s/2.5s defaults, which
            // are tight enough to drop a legitimate publisher on a poor
            // network between keyframes. The configuration layer resolves
            // these from `peer_timeout`; this value is what a caller
            // constructing the transport directly gets.
            timeouts: RtmpTimeouts {
                handshake_read: Some(Duration::from_secs(10)),
                session_read: Some(Duration::from_secs(10)),
                write: Some(Duration::from_secs(10)),
            },
            maximum_reassembly_bytes: nz::usize!(16 * 1024 * 1024),
            maximum_queued_payload_bytes: nz::usize!(16 * 1024 * 1024),
            maximum_message_bytes: nz::usize!(8 * 1024 * 1024),
            input_limits: InputLimits::permissive(),
            protocol: IngestProtocol::Rtmp,
        }
    }
}

impl RtmpConfig {
    fn validate(self) -> Result<Self, TransportError> {
        if self.maximum_publish_wait.is_zero() {
            return Err(invalid_request("maximum RTMP publish wait must be nonzero"));
        }
        if self.maximum_reassembly_bytes.get() < self.maximum_message_bytes.get() {
            return Err(invalid_request(
                "the RTMP reassembly budget must fit one maximum-sized message",
            ));
        }
        if self.maximum_queued_payload_bytes.get() < self.maximum_message_bytes.get() {
            return Err(invalid_request(
                "the RTMP packet queue must fit one maximum-sized message",
            ));
        }
        Ok(self)
    }
}

/// An RTMP connection paused at its first publish command.
///
/// One RTMP connection maps to one publication. Although RTMP permits multiple
/// stream IDs on a connection, the session layer deliberately admits and owns
/// publications independently.
pub struct RtmpPendingPublish {
    request: PublishRequest,
    decision: oneshot::Sender<PublishDecision>,
    ingress: IngressReader,
    config: RtmpConfig,
    session: JoinHandle<SessionResult>,
}

impl RtmpPendingPublish {
    /// Runs the RTMP handshake through the first publish command.
    ///
    /// The publish name is retained exactly as the resource name and presented
    /// credential. Keeping that policy here makes a future query/token mapper a
    /// transport-only change.
    pub async fn handshake<S>(
        io: S,
        remote_address: SocketAddr,
        config: RtmpConfig,
    ) -> Result<Self, TransportError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let config = config.validate()?;
        let (ingress, writer) = crate::source::rtmp::channel(config.maximum_queued_payload_bytes);
        let supervisor = writer.clone();
        let (publish_tx, publish_rx) = oneshot::channel();
        let handler = MediaHandler {
            remote_address,
            protocol: config.protocol,
            publish: Some(publish_tx),
            writer,
            active_stream_id: None,
            budget: None,
            maximum_message_bytes: config.maximum_message_bytes.get(),
        };
        let mut session = tokio::spawn(async move {
            let result = run_server_session(io, handler, config).await;
            match &result {
                Ok(state) => supervisor.finish(*state),
                Err(error) => supervisor.fail(error.to_string()),
            }
            result
        });

        let attempt = if let Ok(result) = tokio::time::timeout(config.maximum_publish_wait, async {
            tokio::select! {
                attempt = publish_rx => attempt.map_err(|_| {
                    TransportError::Handshake("RTMP connection ended before publishing".into())
                }),
                result = &mut session => Err(session_handshake_error(result)),
            }
        })
        .await
        {
            result?
        } else {
            session.abort();
            return Err(TransportError::Handshake(
                "RTMP publisher did not publish before the deadline".into(),
            ));
        };

        Ok(Self {
            request: attempt.request,
            decision: attempt.decision,
            ingress,
            config,
            session,
        })
    }

    pub async fn handshake_tcp(
        stream: TcpStream,
        config: RtmpConfig,
    ) -> Result<Self, TransportError> {
        let remote_address = stream.peer_addr().map_err(|error| {
            TransportError::Handshake(format!("could not identify the RTMP peer: {error}").into())
        })?;
        Self::handshake(stream, remote_address, config).await
    }
}

impl PendingPublish for RtmpPendingPublish {
    fn publish_request(&self) -> Result<PublishRequest, TransportError> {
        Ok(self.request.clone())
    }

    fn accept(
        self: Box<Self>,
        grant: PublishGrant,
        meters: Arc<dyn SourceMeters>,
    ) -> BoxFuture<'static, Result<AcceptedPublish, TransportError>> {
        Box::pin(async move {
            let Self {
                decision,
                ingress,
                config,
                session,
                ..
            } = *self;
            let budget = meters.pipeline_budget().cloned();
            let source = RtmpPacketSource::new(ingress, config.input_limits, meters)
                .map_err(|error| TransportError::Accept(error.to_string().into()))?;
            let (completion_tx, completion_rx) = oneshot::channel();
            decision
                .send(PublishDecision::Accept(completion_tx, budget))
                .map_err(|_| {
                    TransportError::Accept(
                        "RTMP connection ended before acceptance completed".into(),
                    )
                })?;
            completion_rx
                .await
                .map_err(|_| {
                    TransportError::Accept(
                        "RTMP connection ended before acceptance completed".into(),
                    )
                })?
                .map_err(TransportError::Accept)?;
            Ok(AcceptedPublish {
                source: Box::new(RtmpSessionSource { source, session }),
                grant,
            })
        })
    }

    fn reject(
        self: Box<Self>,
        rejection: PublishRejection,
    ) -> BoxFuture<'static, Result<(), TransportError>> {
        Box::pin(async move {
            let (completion_tx, completion_rx) = oneshot::channel();
            let Self {
                decision, session, ..
            } = *self;
            decision
                .send(PublishDecision::Reject(rejection, completion_tx))
                .map_err(|_| {
                    TransportError::Reject(
                        "RTMP connection ended before rejection completed".into(),
                    )
                })?;
            completion_rx.await.map_err(|_| {
                TransportError::Reject("RTMP connection ended before rejection completed".into())
            })?;
            session.abort();
            Ok(())
        })
    }
}

struct RtmpSessionSource {
    source: RtmpPacketSource,
    session: JoinHandle<SessionResult>,
}

impl PacketSource for RtmpSessionSource {
    fn discover(
        &mut self,
        limits: DiscoveryLimits,
    ) -> BoxFuture<'_, Result<DiscoveryReport, SourceError>> {
        self.source.discover(limits)
    }

    fn fill<'a>(
        &'a mut self,
        out: &'a mut dyn Appender<Packet>,
    ) -> BoxFuture<'a, Result<InputState, SourceError>> {
        self.source.fill(out)
    }
}

impl Drop for RtmpSessionSource {
    fn drop(&mut self) {
        self.session.abort();
    }
}

struct PublishAttempt {
    request: PublishRequest,
    decision: oneshot::Sender<PublishDecision>,
}

#[derive(Debug)]
enum PublishDecision {
    Accept(
        oneshot::Sender<Result<(), Box<str>>>,
        Option<crate::domain::PipelineBudget>,
    ),
    Reject(PublishRejection, oneshot::Sender<()>),
}

enum PublishOutcome {
    Accepted,
    Rejected {
        rejection: PublishRejection,
        completion: oneshot::Sender<()>,
    },
}

struct MediaHandler {
    remote_address: SocketAddr,
    protocol: IngestProtocol,
    publish: Option<oneshot::Sender<PublishAttempt>>,
    writer: IngressWriter,
    active_stream_id: Option<u32>,
    budget: Option<crate::domain::PipelineBudget>,
    maximum_message_bytes: usize,
}

impl MediaHandler {
    fn coalesce(&self, data: rtmpx::Payload) -> Result<Bytes, Box<str>> {
        use rtmpx::Segments;
        let Some(budget) = &self.budget else {
            // Before admission there is no budget. `into_bytes` copies only
            // when the message spans several segments.
            return Ok(data.into_bytes());
        };
        let single = data.segment_count() <= 1;
        if single && data.len() >= COMPACT_BELOW {
            return self.account(data.into_bytes());
        }
        // Multi-segment messages need a contiguous copy anyway; small ones are
        // compacted. Either way, charge before allocating the copy.
        let charge = budget
            .try_reserve(
                data.len()
                    .saturating_add(std::mem::size_of::<IngressEvent>()),
                crate::domain::Stage::RtmpCoalescing,
            )
            .map_err(|error| error.to_string().into_boxed_str())?;
        let bytes = if single {
            Bytes::copy_from_slice(&data.into_bytes())
        } else {
            data.into_bytes()
        };
        Ok(crate::domain::Payload::reserved_bytes(bytes, charge).into_bytes())
    }

    fn account(&self, bytes: Bytes) -> Result<Bytes, Box<str>> {
        let mut payload = crate::domain::Payload::from_bytes(bytes);
        if let Some(budget) = &self.budget {
            payload
                .account(
                    budget,
                    std::mem::size_of::<IngressEvent>(),
                    crate::domain::Stage::RtmpIngress,
                )
                .map_err(|error| error.to_string().into_boxed_str())?;
        }
        Ok(payload.into_bytes())
    }

    async fn send(&mut self, event: IngressEvent) -> Result<(), Box<str>> {
        let required = event.queued_bytes();
        if required > self.maximum_message_bytes {
            self.writer.fail(
                format!(
                    "RTMP media message was {required} bytes, above the permitted {}",
                    self.maximum_message_bytes
                )
                .into_boxed_str(),
            );
            return Err("RTMP media payload exceeds configured message limit".into());
        }
        self.writer.send(event).await.map_err(|error| {
            self.writer.fail(error.to_string());
            match error {
                IngressSendError::TooLarge { .. } => {
                    "RTMP media payload exceeds the packet queue".into()
                }
                other => other.to_string().into_boxed_str(),
            }
        })
    }

    async fn on_publish(
        &mut self,
        stream_id: u32,
        app_name: &str,
        stream_name: &str,
    ) -> Result<PublishOutcome, Box<str>> {
        if self.active_stream_id.is_some() || app_name.is_empty() || stream_name.is_empty() {
            return Err("invalid or duplicate RTMP publish request".into());
        }
        let publish = self
            .publish
            .take()
            .ok_or_else(|| Box::<str>::from("RTMP connection attempted a second publication"))?;
        let (decision_tx, decision_rx) = oneshot::channel();
        let request = PublishRequest {
            protocol: self.protocol,
            resource: PublishResource {
                namespace: Some(app_name.to_owned()),
                name: stream_name.to_owned(),
            },
            credential: PresentedCredential::new(stream_name.as_bytes()),
            client: ClientInfo {
                remote_address: self.remote_address,
                encoder: None,
                protocol_version: None,
            },
        };
        publish
            .send(PublishAttempt {
                request,
                decision: decision_tx,
            })
            .map_err(|_| Box::<str>::from("publication admission receiver closed"))?;

        match decision_rx
            .await
            .map_err(|_| Box::<str>::from("publication admission decision was dropped"))?
        {
            PublishDecision::Accept(completion, budget) => {
                self.budget = budget;
                self.active_stream_id = Some(stream_id);
                let _ = completion.send(Ok(()));
                Ok(PublishOutcome::Accepted)
            }
            PublishDecision::Reject(rejection, completion) => Ok(PublishOutcome::Rejected {
                rejection,
                completion,
            }),
        }
    }

    fn on_unpublish(&mut self, stream_id: u32) -> Result<(), Box<str>> {
        if self.active_stream_id != Some(stream_id) {
            return Err("RTMP unpublish did not match the active stream".into());
        }
        self.active_stream_id = None;
        self.writer.finish(InputState::Closed);
        Ok(())
    }

    async fn on_audio(
        &mut self,
        stream_id: u32,
        timestamp: u32,
        media: ValidatedMedia<rtmpx::ParsedAudio>,
    ) -> Result<(), Box<str>> {
        self.require_active(stream_id)?;
        self.send(IngressEvent::Audio { timestamp, media }).await
    }

    async fn on_video(
        &mut self,
        stream_id: u32,
        timestamp: u32,
        media: ValidatedMedia<rtmpx::ParsedVideo>,
    ) -> Result<(), Box<str>> {
        self.require_active(stream_id)?;
        self.send(IngressEvent::Video { timestamp, media }).await
    }

    async fn on_metadata(
        &mut self,
        stream_id: u32,
        metadata: ValidatedMetadata,
    ) -> Result<(), Box<str>> {
        self.require_active(stream_id)?;
        self.send(IngressEvent::Metadata(metadata)).await
    }

    async fn on_script(
        &mut self,
        stream_id: u32,
        timestamp: u32,
        payload: Bytes,
    ) -> Result<(), Box<str>> {
        self.require_active(stream_id)?;
        self.send(IngressEvent::Script { timestamp, payload }).await
    }

    fn require_active(&self, stream_id: u32) -> Result<(), Box<str>> {
        if self.active_stream_id != Some(stream_id) {
            return Err("RTMP media arrived outside the active publication".into());
        }
        Ok(())
    }
}

type SessionResult = Result<InputState, Box<str>>;

async fn run_server_session<S>(
    mut io: S,
    mut handler: MediaHandler,
    config: RtmpConfig,
) -> SessionResult
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut read_buffer = vec![0_u8; 16 * 1024];
    let mut handshake = Handshake::new(HandshakeRole::Server);
    let carry = loop {
        let read = timed_read(
            &mut io,
            &mut read_buffer,
            config.timeouts.handshake_read,
            "RTMP handshake read",
        )
        .await?;
        if read == 0 {
            return Err("RTMP peer closed during handshake".into());
        }
        match handshake
            .process_bytes(&read_buffer[..read])
            .map_err(|error| format!("RTMP handshake failed: {error:?}").into_boxed_str())?
        {
            HandshakeProgress::InProgress { response_bytes } => {
                timed_write(&mut io, &response_bytes, config.timeouts.write).await?;
            }
            HandshakeProgress::Completed {
                response_bytes,
                remaining_bytes,
            } => {
                timed_write(&mut io, &response_bytes, config.timeouts.write).await?;
                break remaining_bytes;
            }
        }
    };

    let mut session_config = ServerSessionConfig::new();
    session_config.window_ack_size = 2_500_000;
    session_config.decoder_limits.maximum_message_size = config.maximum_message_bytes.get();
    session_config.decoder_limits.maximum_buffered_bytes = config.maximum_reassembly_bytes.get();
    session_config.session_limits.max_streams = 1;
    session_config.payload_pool = Some(rtmpx::PayloadPool::new(rtmpx::PayloadPoolConfig {
        max_cached_payloads: 2,
        max_descriptors_per_payload: 4096,
    }));
    let mut session = ServerSession::new(session_config)
        .map_err(|error| format!("could not create RTMP session: {error}").into_boxed_str())?;
    let mut input = Bytes::from(carry);
    let mut buffer = BytesMut::new();
    loop {
        let state =
            process_session_input(&mut io, &mut session, &mut handler, config, &mut input).await?;
        if !state.is_open() {
            return Ok(state);
        }
        // A leased slab remains charged through decoder and elementary-unit
        // slices. The parser never needs its own independently sized pool.
        let read_charge = handler
            .budget
            .as_ref()
            .map(|budget| budget.try_reserve(READ_SLAB, crate::domain::Stage::RtmpReceive))
            .transpose()
            .map_err(|error| error.to_string().into_boxed_str())?;
        buffer.reserve(READ_SLAB);
        let read = async { (&mut io).take(READ_SLAB as u64).read_buf(&mut buffer).await };
        let count = match config.timeouts.session_read {
            Some(duration) => tokio::time::timeout(duration, read)
                .await
                .map_err(|_| Box::<str>::from("RTMP session read timed out"))?,
            None => read.await,
        }
        .map_err(|error| format!("RTMP session read failed: {error}").into_boxed_str())?;
        if count == 0 {
            return Ok(InputState::Interrupted);
        }
        input = buffer.split().freeze();
        if let Some(charge) = read_charge {
            input = crate::domain::Payload::reserved_bytes(input, charge).into_bytes();
            // Avoid recycling capacity while another slab still owns a view.
            buffer = BytesMut::with_capacity(0);
        }
    }
}

#[allow(clippy::too_many_lines)] // Keep the protocol event taxonomy visible in one dispatcher.
async fn process_session_input<S>(
    io: &mut S,
    session: &mut ServerSession,
    handler: &mut MediaHandler,
    config: RtmpConfig,
    input: &mut Bytes,
) -> Result<InputState, Box<str>>
where
    S: AsyncWrite + Unpin,
{
    while let Some(output) = session
        .receive(input)
        .map_err(|error| format!("invalid RTMP input: {error}").into_boxed_str())?
    {
        match output {
            ServerOutput::Packet(packet) => timed_packet(io, packet, config.timeouts.write).await?,
            ServerOutput::Event(event) => match event {
                ServerEvent::ConnectionRequested {
                    request_id,
                    additional_properties,
                    ..
                } => {
                    let publisher =
                        EnhancedCapabilities::parse(&additional_properties, ENHANCED_VALIDATION)
                            .map_err(String::into_boxed_str)?;
                    session
                        .accept_request_with_properties(
                            request_id,
                            connect_result_properties(&publisher),
                        )
                        .map_err(|error| error.to_string().into_boxed_str())?;
                }
                ServerEvent::PublishStreamRequested {
                    request_id,
                    app_name,
                    stream_key,
                    stream_id,
                    ..
                } => {
                    match handler
                        .on_publish(stream_id.get(), &app_name, &stream_key)
                        .await?
                    {
                        PublishOutcome::Accepted => session
                            .accept_request(request_id)
                            .map_err(|error| error.to_string().into_boxed_str())?,
                        PublishOutcome::Rejected {
                            rejection,
                            completion,
                        } => {
                            let (code, description) = publish_rejection_status(rejection);
                            session
                                .reject_request(request_id, code, description)
                                .map_err(|error| error.to_string().into_boxed_str())?;
                            drain_control(io, session, config.timeouts.write).await?;
                            let _ = completion.send(());
                            return Ok(InputState::Interrupted);
                        }
                    }
                }
                ServerEvent::AudioDataReceived {
                    data,
                    timestamp,
                    stream_id,
                    ..
                } => {
                    // The codec pipeline needs contiguous samples. Reuse a single segment,
                    // otherwise coalesce once here; the RTMP decoder itself keeps slices.
                    let media =
                        ValidatedMedia::parse_audio(handler.coalesce(data)?, ENHANCED_VALIDATION)
                            .map_err(|error| error.to_string().into_boxed_str())?;
                    handler
                        .on_audio(stream_id.get(), timestamp.value, media)
                        .await?;
                }
                ServerEvent::VideoDataReceived {
                    data,
                    timestamp,
                    stream_id,
                    ..
                } => {
                    let media =
                        ValidatedMedia::parse_video(handler.coalesce(data)?, ENHANCED_VALIDATION)
                            .map_err(|error| error.to_string().into_boxed_str())?;
                    handler
                        .on_video(stream_id.get(), timestamp.value, media)
                        .await?;
                }
                ServerEvent::StreamDataReceived {
                    message, stream_id, ..
                } => {
                    if message
                        .metadata()
                        .map_err(|error| error.to_string().into_boxed_str())?
                        .is_some()
                    {
                        let metadata = ValidatedMetadata::parse(message, ENHANCED_VALIDATION)
                            .map_err(|error| error.to_string().into_boxed_str())?;
                        handler.on_metadata(stream_id.get(), metadata).await?;
                    } else {
                        let timestamp = message.timestamp().value;
                        handler
                            .on_script(
                                stream_id.get(),
                                timestamp,
                                handler.coalesce(message.into_payload())?,
                            )
                            .await?;
                    }
                }
                ServerEvent::PublishStreamFinished { stream_id, .. } => {
                    handler.on_unpublish(stream_id.get())?;
                    return Ok(InputState::Closed);
                }
                ServerEvent::PlayStreamRequested { request_id, .. } => {
                    session
                        .reject_request(
                            request_id,
                            "NetStream.Play.Failed",
                            "this endpoint only accepts publishers",
                        )
                        .map_err(|error| error.to_string().into_boxed_str())?;
                }
                _ => {}
            },
            _ => {}
        }
    }
    Ok(InputState::Open)
}

fn publish_rejection_status(rejection: PublishRejection) -> (&'static str, &'static str) {
    match rejection {
        PublishRejection::Unauthorized => (
            "NetStream.Publish.Denied",
            "publisher authentication failed",
        ),
        PublishRejection::Forbidden => (
            "NetStream.Publish.Denied",
            "publisher is not allowed to publish this stream",
        ),
        PublishRejection::AlreadyPublished => (
            "NetStream.Publish.BadName",
            "stream is already being published",
        ),
        PublishRejection::ServiceUnavailable => (
            "NetStream.Publish.Failed",
            "publication service is unavailable",
        ),
    }
}

/// Extra properties for the connect `_result`.
///
/// State this server's Enhanced RTMP capabilities only to a publisher that
/// advertised Enhanced RTMP, as the specification has the server answer the
/// client. Every other publisher gets the plain RTMP 1.0 `_result`: the
/// Blackmagic ATEM Mini Pro hangs up right after a reply that carries
/// capability fields it did not ask for, before it asks to publish.
fn connect_result_properties(publisher: &EnhancedCapabilities) -> rtmpx::amf0::Amf0Object {
    if publisher.advertises_enhanced_rtmp() {
        enhanced_server_capabilities()
    } else {
        rtmpx::amf0::Amf0Object::new()
    }
}

fn enhanced_server_capabilities() -> rtmpx::amf0::Amf0Object {
    use rtmpx::amf0::Amf0Value;
    let video = ["avc1", "hvc1", "av01"];
    let audio = ["mp4a", "Opus"];
    let info_map = |values: &[&str]| {
        Amf0Value::Object(
            values
                .iter()
                .map(|value| ((*value).to_owned(), Amf0Value::Number(1.0)))
                .collect(),
        )
    };
    rtmpx::amf0::Amf0Object::from([
        (
            "fourCcList".to_owned(),
            Amf0Value::StrictArray(
                video
                    .into_iter()
                    .chain(audio)
                    .map(|value| Amf0Value::Utf8String(value.to_owned()))
                    .collect(),
            ),
        ),
        ("videoFourCcInfoMap".to_owned(), info_map(&video)),
        ("audioFourCcInfoMap".to_owned(), info_map(&audio)),
        ("capsEx".to_owned(), Amf0Value::Number(14.0)),
    ])
}

async fn drain_control<S: AsyncWrite + Unpin>(
    io: &mut S,
    session: &mut ServerSession,
    timeout: Option<Duration>,
) -> Result<(), Box<str>> {
    while let Some(output) = session
        .receive(&mut Bytes::new())
        .map_err(|error| error.to_string().into_boxed_str())?
    {
        if let ServerOutput::Packet(packet) = output {
            timed_packet(io, packet, timeout).await?;
        }
    }
    Ok(())
}

async fn timed_packet<S: AsyncWrite + Unpin>(
    io: &mut S,
    mut packet: rtmpx::Packet,
    timeout: Option<Duration>,
) -> Result<(), Box<str>> {
    let write = async {
        while !packet.is_complete() {
            let mut slices = [std::io::IoSlice::new(&[]); 32];
            let count = packet.io_slices(&mut slices);
            match io.write_vectored(&slices[..count]).await {
                Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
                Ok(written) => packet.advance(written),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        io.flush().await
    };
    match timeout {
        Some(duration) => tokio::time::timeout(duration, write)
            .await
            .map_err(|_| Box::<str>::from("RTMP write timed out"))?,
        None => write.await,
    }
    .map_err(|error| format!("RTMP write failed: {error}").into_boxed_str())
}

async fn timed_read<S>(
    io: &mut S,
    buffer: &mut [u8],
    timeout: Option<Duration>,
    operation: &'static str,
) -> Result<usize, Box<str>>
where
    S: AsyncRead + Unpin,
{
    match timeout {
        Some(duration) => tokio::time::timeout(duration, io.read(buffer))
            .await
            .map_err(|_| format!("{operation} timed out").into_boxed_str())?
            .map_err(|error| format!("{operation} failed: {error}").into_boxed_str()),
        None => io
            .read(buffer)
            .await
            .map_err(|error| format!("{operation} failed: {error}").into_boxed_str()),
    }
}

async fn timed_write<S>(io: &mut S, bytes: &[u8], timeout: Option<Duration>) -> Result<(), Box<str>>
where
    S: AsyncWrite + Unpin,
{
    if bytes.is_empty() {
        return Ok(());
    }
    let write = async {
        io.write_all(bytes).await?;
        io.flush().await
    };
    match timeout {
        Some(duration) => tokio::time::timeout(duration, write)
            .await
            .map_err(|_| Box::<str>::from("RTMP write timed out"))?
            .map_err(|error| format!("RTMP write failed: {error}").into_boxed_str()),
        None => write
            .await
            .map_err(|error| format!("RTMP write failed: {error}").into_boxed_str()),
    }
}

fn invalid_request(message: &'static str) -> TransportError {
    TransportError::InvalidPublishRequest(message.into())
}

fn session_handshake_error(
    result: Result<SessionResult, tokio::task::JoinError>,
) -> TransportError {
    let message = match result {
        Ok(Ok(_)) => "RTMP connection ended before publishing".into(),
        Ok(Err(error)) => format!("RTMP session failed before publishing: {error}"),
        Err(error) => format!("RTMP session task failed before publishing: {error}"),
    };
    TransportError::Handshake(message.into())
}

#[cfg(test)]
mod tests {
    use bytes::{Bytes, BytesMut};
    use rtmpx::{
        EnhancedValidationMode,
        amf0::{Amf0Object, Amf0Value},
        chunk_io::{ChunkEncoder, ContiguousDecoder},
        messages::{RawMessage, RtmpMessage},
        time::RtmpTimestamp,
    };

    use crate::{
        domain::Codec,
        observe::{ProcessMeters, SessionMeters},
        source::{
            DiscoveryLimits, PacketSource,
            rtmp::{IngressEvent, IngressReader, RtmpPacketSource},
        },
    };

    use super::*;

    #[test]
    fn shared_core_advances_a_new_type_three_message_by_the_previous_delta() {
        let mut wire = BytesMut::new();
        // Type 0: absolute timestamp 100, three-byte audio message.
        wire.extend_from_slice(&[
            0x04, 0x00, 0x00, 0x64, 0x00, 0x00, 0x03, 0x08, 0x01, 0x00, 0x00, 0x00,
        ]);
        wire.extend_from_slice(b"aaa");
        // Type 1: delta 21, same stream with a new three-byte payload.
        wire.extend_from_slice(&[0x44, 0x00, 0x00, 0x15, 0x00, 0x00, 0x03, 0x08]);
        wire.extend_from_slice(b"bbb");
        // Type 3: a complete new message reusing the delta, length, and type.
        wire.extend_from_slice(&[0xc4]);
        wire.extend_from_slice(b"ccc");
        let mut reader = ContiguousDecoder::new();

        let first = reader
            .get_next_message(&wire)
            .expect("first chunk is valid")
            .expect("first message is complete");
        let second = reader
            .get_next_message(&[])
            .expect("second chunk is valid")
            .expect("second message is complete");
        let third = reader
            .get_next_message(&[])
            .expect("third chunk is valid")
            .expect("third message is complete");

        assert_eq!(first.timestamp.value, 100);
        assert_eq!(second.timestamp.value, 121);
        assert_eq!(third.timestamp.value, 142);
        assert_eq!(third.data.as_ref(), b"ccc");
    }

    #[test]
    fn shared_core_keeps_a_type_three_continuation_on_the_same_timestamp() {
        let mut wire = BytesMut::new();
        // The 130-byte message exceeds RTMP's initial 128-byte chunk size.
        wire.extend_from_slice(&[
            0x04, 0x00, 0x00, 0x64, 0x00, 0x00, 0x82, 0x08, 0x01, 0x00, 0x00, 0x00,
        ]);
        wire.extend_from_slice(&[b'a'; 128]);
        wire.extend_from_slice(&[0xc4, b'b', b'b']);
        let mut reader = ContiguousDecoder::new();

        let message = reader
            .get_next_message(&wire)
            .expect("continuation chunk is valid")
            .expect("partial chunks form one complete message");

        assert_eq!(message.timestamp.value, 100);
        assert_eq!(message.data.len(), 130);
    }

    fn handler(
        capacity: NonZeroUsize,
        maximum_message_bytes: usize,
    ) -> (
        MediaHandler,
        oneshot::Receiver<PublishAttempt>,
        IngressReader,
    ) {
        let (reader, writer) = crate::source::rtmp::channel(capacity);
        let (publish, attempt) = oneshot::channel();
        (
            MediaHandler {
                remote_address: "127.0.0.1:1935".parse().expect("constant is valid"),
                protocol: IngestProtocol::Rtmp,
                publish: Some(publish),
                writer,
                active_stream_id: None,
                budget: None,
                maximum_message_bytes,
            },
            attempt,
            reader,
        )
    }

    async fn accept(
        mut handler: MediaHandler,
        attempt: oneshot::Receiver<PublishAttempt>,
        stream_id: u32,
        app: &str,
        name: &str,
    ) -> MediaHandler {
        let app = app.to_owned();
        let name = name.to_owned();
        let publish = tokio::spawn(async move {
            let result = handler.on_publish(stream_id, &app, &name).await;
            (handler, result)
        });
        let attempt = attempt.await.expect("publish attempt was delivered");
        let (completion_tx, completion_rx) = oneshot::channel();
        attempt
            .decision
            .send(PublishDecision::Accept(completion_tx, None))
            .expect("handler still awaits decision");
        completion_rx
            .await
            .expect("completion was sent")
            .expect("acceptance completed");
        let (handler, result) = publish.await.expect("handler task did not panic");
        result.expect("publication was accepted");
        handler
    }

    #[tokio::test]
    async fn admission_gates_media_until_the_publish_is_accepted() {
        let (handler, attempt, reader) = handler(nz::usize!(1024), 512);
        let handler = accept(handler, attempt, 7, "live", "camera-key").await;
        assert_eq!(handler.active_stream_id, Some(7));
        drop(reader);
    }

    #[tokio::test]
    async fn publish_request_keeps_the_stream_key_as_the_credential() {
        let (mut handler, attempt, _reader) = handler(nz::usize!(1024), 512);
        let publish = tokio::spawn(async move {
            let result = handler.on_publish(7, "live", "camera-key").await;
            (handler, result)
        });
        let attempt = attempt.await.expect("publish attempt was delivered");
        assert_eq!(attempt.request.protocol, IngestProtocol::Rtmp);
        assert_eq!(attempt.request.resource.namespace.as_deref(), Some("live"));
        assert_eq!(attempt.request.resource.name, "camera-key");
        assert_eq!(attempt.request.credential.expose(), b"camera-key");
        let (completion_tx, _completion_rx) = oneshot::channel();
        attempt
            .decision
            .send(PublishDecision::Accept(completion_tx, None))
            .expect("handler still awaits decision");
        let (_handler, result) = publish.await.expect("handler task did not panic");
        assert!(result.is_ok());
    }

    /// Feeds one client message into the session, pumping server replies back
    /// through the deserializer so later responses decode against the same
    /// chunk state.
    fn exchange(
        session: &mut ServerSession,
        serializer: &mut ChunkEncoder,
        deserializer: &mut ContiguousDecoder,
        message: &RawMessage,
    ) -> (Vec<RtmpMessage>, Vec<ServerEvent>) {
        let packet = serializer
            .encode(message.as_ref(), rtmpx::EncodeOptions::default())
            .expect("test message serializes");
        drain(deserializer, session, &mut Bytes::from(packet.to_vec()))
    }

    /// Splits session results into decoded server messages and raised events,
    /// keeping the deserializer in step with the server chunk stream.
    fn drain(
        deserializer: &mut ContiguousDecoder,
        session: &mut ServerSession,
        input: &mut Bytes,
    ) -> (Vec<RtmpMessage>, Vec<ServerEvent>) {
        let mut messages = Vec::new();
        let mut events = Vec::new();
        while let Some(result) = session.receive(input).expect("session accepts input") {
            match result {
                ServerOutput::Packet(packet) => {
                    let mut next = deserializer
                        .get_next_message(&packet.to_vec())
                        .expect("server bytes decode");
                    loop {
                        match next {
                            Some(payload) => {
                                let message =
                                    payload.to_rtmp_message().expect("server message decodes");
                                if let RtmpMessage::SetChunkSize { size } = &message {
                                    deserializer
                                        .set_chunk_size(*size as usize)
                                        .expect("chunk size is valid");
                                }
                                messages.push(message);
                            }
                            None => break,
                        }
                        next = deserializer
                            .get_next_message(&[])
                            .expect("buffered bytes decode");
                    }
                }
                ServerOutput::Event(event) => events.push(event),
                _ => {}
            }
        }
        (messages, events)
    }

    /// One command the server wrote back.
    #[derive(Debug)]
    struct Reply {
        name: String,
        transaction_id: f64,
        command_object: Amf0Value,
        arguments: Vec<Amf0Value>,
    }

    /// A publisher that sends one command at a time through
    /// `process_session_input`, as an encoder that waits for every reply does.
    struct Publisher {
        session: ServerSession,
        handler: MediaHandler,
        attempt: Option<oneshot::Receiver<PublishAttempt>>,
        _reader: IngressReader,
        encoder: ChunkEncoder,
        decoder: ContiguousDecoder,
    }

    impl Publisher {
        fn new() -> Self {
            let (handler, attempt, reader) = handler(nz::usize!(1024), 512);
            Self {
                session: ServerSession::new(ServerSessionConfig::new())
                    .expect("session config is valid"),
                handler,
                attempt: Some(attempt),
                _reader: reader,
                encoder: ChunkEncoder::new(),
                decoder: ContiguousDecoder::new(),
            }
        }

        /// Connects with `properties` added to the connect object.
        async fn connect(&mut self, properties: Amf0Object) -> Vec<Reply> {
            let mut command_object = Amf0Object::from([
                ("app".into(), Amf0Value::Utf8String("live".into())),
                (
                    "tcUrl".into(),
                    Amf0Value::Utf8String("rtmp://ingest/live".into()),
                ),
            ]);
            command_object.extend(properties);
            self.command(
                "connect",
                1.0,
                Amf0Value::Object(command_object),
                Vec::new(),
                0,
            )
            .await
        }

        /// Sends one AMF0 command and returns the commands the server wrote
        /// back, in order. Admission accepts a `publish`.
        async fn command(
            &mut self,
            name: &str,
            transaction_id: f64,
            command_object: Amf0Value,
            arguments: Vec<Amf0Value>,
            stream_id: u32,
        ) -> Vec<Reply> {
            let message = RtmpMessage::Amf0Command {
                command_name: name.into(),
                transaction_id,
                command_object,
                additional_arguments: arguments,
            }
            .into_raw_message(RtmpTimestamp::new(0), stream_id)
            .expect("command encodes");
            let packet = self
                .encoder
                .encode(message.as_ref(), rtmpx::EncodeOptions::default())
                .expect("command serializes");
            let mut input = Bytes::from(packet.to_vec());
            let mut written = Vec::new();
            let process = process_session_input(
                &mut written,
                &mut self.session,
                &mut self.handler,
                RtmpConfig::default(),
                &mut input,
            );
            let state = if name == "publish" {
                let attempt = self.attempt.take().expect("one publish per publisher");
                let admit = async move {
                    let attempt = attempt.await.expect("publish attempt was delivered");
                    let (completion_tx, completion_rx) = oneshot::channel();
                    attempt
                        .decision
                        .send(PublishDecision::Accept(completion_tx, None))
                        .expect("handler still awaits decision");
                    completion_rx
                        .await
                        .expect("completion was sent")
                        .expect("acceptance completed");
                };
                tokio::join!(process, admit).0
            } else {
                process.await
            }
            .expect("the transport accepts the command");
            assert!(state.is_open(), "{name} closed the session");
            self.replies(&written)
        }

        fn replies(&mut self, written: &[u8]) -> Vec<Reply> {
            let mut replies = Vec::new();
            let mut next = self
                .decoder
                .get_next_message(written)
                .expect("server bytes decode");
            while let Some(payload) = next {
                match payload.to_rtmp_message().expect("server message decodes") {
                    RtmpMessage::SetChunkSize { size } => self
                        .decoder
                        .set_chunk_size(size as usize)
                        .expect("chunk size is valid"),
                    RtmpMessage::Amf0Command {
                        command_name,
                        transaction_id,
                        command_object,
                        additional_arguments,
                    } => replies.push(Reply {
                        name: command_name,
                        transaction_id,
                        command_object,
                        arguments: additional_arguments,
                    }),
                    _ => {}
                }
                next = self
                    .decoder
                    .get_next_message(&[])
                    .expect("buffered bytes decode");
            }
            replies
        }
    }

    const ENHANCED_CONNECT_FIELDS: [&str; 4] = [
        "fourCcList",
        "videoFourCcInfoMap",
        "audioFourCcInfoMap",
        "capsEx",
    ];

    /// The connect `_result`'s command and info objects. It must be the first
    /// command the server writes and answer connect's transaction 1.
    // Transaction ids are small integers, so comparing them exactly is sound.
    #[allow(clippy::float_cmp)]
    fn connect_result(replies: &[Reply]) -> (&Amf0Object, &Amf0Object) {
        let first = replies.first().expect("the server answered connect");
        assert_eq!(
            (first.name.as_str(), first.transaction_id),
            ("_result", 1.0),
            "the first command must answer connect: {replies:?}"
        );
        let Amf0Value::Object(properties) = &first.command_object else {
            panic!("connect _result has no command object: {first:?}");
        };
        let [Amf0Value::Object(info)] = first.arguments.as_slice() else {
            panic!("connect _result has no info object: {first:?}");
        };
        (properties, info)
    }

    // The publisher drive below is the test: an encoder that waits for each
    // reply stops at the first one missing. The `_result` stream id is a small
    // server-assigned integer, and transaction ids are small integers.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::float_cmp
    )]
    #[tokio::test]
    async fn a_legacy_publisher_gets_plain_replies_through_publish() {
        let mut publisher = Publisher::new();
        // What FMLE-style hardware encoders send. `videoFunction` 1 (client
        // seek) and `audioFunction` are Flash-era, not an Enhanced RTMP
        // advertisement.
        let replies = publisher
            .connect(Amf0Object::from([
                ("flashVer".into(), Amf0Value::Utf8String("FMLE/3.0".into())),
                ("audioCodecs".into(), Amf0Value::Number(3575.0)),
                ("videoCodecs".into(), Amf0Value::Number(252.0)),
                ("videoFunction".into(), Amf0Value::Number(1.0)),
                ("audioFunction".into(), Amf0Value::Number(1.0)),
            ]))
            .await;
        let (properties, info) = connect_result(&replies);
        for field in ENHANCED_CONNECT_FIELDS {
            assert!(
                !properties.contains_key(field) && !info.contains_key(field),
                "the connect _result carries {field}: {replies:?}"
            );
        }
        let mut keys: Vec<&str> = info.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["code", "description", "level", "objectEncoding"]);
        assert_eq!(
            info.get("code"),
            Some(&Amf0Value::Utf8String(
                "NetConnection.Connect.Success".into()
            ))
        );

        for (transaction_id, name) in [(2.0, "releaseStream"), (3.0, "FCPublish")] {
            let replies = publisher
                .command(
                    name,
                    transaction_id,
                    Amf0Value::Null,
                    vec![Amf0Value::Utf8String("camera-key".into())],
                    0,
                )
                .await;
            assert!(
                replies
                    .iter()
                    .any(|reply| reply.name == "_result" && reply.transaction_id == transaction_id),
                "{name} got no _result: {replies:?}"
            );
        }

        let replies = publisher
            .command("createStream", 4.0, Amf0Value::Null, Vec::new(), 0)
            .await;
        let stream_id = replies
            .iter()
            .find_map(|reply| {
                match (
                    reply.name.as_str(),
                    reply.transaction_id,
                    reply.arguments.as_slice(),
                ) {
                    ("_result", 4.0, [Amf0Value::Number(id)]) => Some(*id as u32),
                    _ => None,
                }
            })
            .unwrap_or_else(|| panic!("createStream got no stream id: {replies:?}"));

        let replies = publisher
            .command(
                "publish",
                5.0,
                Amf0Value::Null,
                vec![
                    Amf0Value::Utf8String("camera-key".into()),
                    Amf0Value::Utf8String("live".into()),
                ],
                stream_id,
            )
            .await;
        let start = Amf0Value::Utf8String("NetStream.Publish.Start".into());
        assert!(
            replies.iter().any(|reply| reply.name == "onStatus"
                && matches!(
                    reply.arguments.as_slice(),
                    [Amf0Value::Object(status)] if status.get("code") == Some(&start)
                )),
            "publish did not start: {replies:?}"
        );
    }

    #[tokio::test]
    async fn an_enhanced_publisher_gets_the_server_capabilities() {
        let replies = Publisher::new()
            .connect(Amf0Object::from([(
                "fourCcList".into(),
                Amf0Value::StrictArray(vec![Amf0Value::Utf8String("hvc1".into())]),
            )]))
            .await;
        let (_, info) = connect_result(&replies);
        for field in ENHANCED_CONNECT_FIELDS {
            assert!(
                info.contains_key(field),
                "the connect _result lacks {field}"
            );
        }
    }

    // The session drive below is the test: splitting the connect/publish
    // choreography across more helpers would hide the sequence under review.
    // The `_result` stream id is a small server-assigned integer, so the
    // float-to-int conversion cannot lose anything in practice.
    #[allow(clippy::too_many_lines)]
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    #[tokio::test]
    async fn script_data_events_are_queued_for_the_packet_source() {
        let (handler, attempt, reader) = handler(nz::usize!(1024), 512);
        let mut session =
            ServerSession::new(ServerSessionConfig::new()).expect("session config is valid");
        let mut serializer = ChunkEncoder::new();
        let mut deserializer = ContiguousDecoder::new();

        // The session only emits script events for an accepted publication,
        // so drive connect, createStream, and publish for real.
        let connect = RtmpMessage::Amf0Command {
            command_name: "connect".into(),
            transaction_id: 1.0,
            command_object: Amf0Value::Object(Amf0Object::from([
                ("app".into(), Amf0Value::Utf8String("live".into())),
                ("objectEncoding".into(), Amf0Value::Number(0.0)),
            ])),
            additional_arguments: Vec::new(),
        }
        .into_raw_message(RtmpTimestamp::new(0), 0)
        .expect("connect encodes");
        let (_, events) = exchange(&mut session, &mut serializer, &mut deserializer, &connect);
        let request_id = match events.as_slice() {
            [ServerEvent::ConnectionRequested { request_id, .. }] => *request_id,
            other => panic!("expected a connection request, got {other:?}"),
        };
        session
            .accept_request(request_id)
            .expect("connection is accepted");
        drain(&mut deserializer, &mut session, &mut Bytes::new());

        let create = RtmpMessage::Amf0Command {
            command_name: "createStream".into(),
            transaction_id: 2.0,
            command_object: Amf0Value::Null,
            additional_arguments: Vec::new(),
        }
        .into_raw_message(RtmpTimestamp::new(0), 0)
        .expect("createStream encodes");
        let (responses, _) = exchange(&mut session, &mut serializer, &mut deserializer, &create);
        let stream_id = responses
            .iter()
            .find_map(|response| match response {
                RtmpMessage::Amf0Command {
                    command_name,
                    additional_arguments,
                    ..
                } if command_name == "_result" => match additional_arguments.as_slice() {
                    [Amf0Value::Number(id)] => Some(*id as u32),
                    _ => None,
                },
                _ => None,
            })
            .expect("server assigns a stream id");

        let publish = RtmpMessage::Amf0Command {
            command_name: "publish".into(),
            transaction_id: 3.0,
            command_object: Amf0Value::Null,
            additional_arguments: vec![
                Amf0Value::Utf8String("camera-key".into()),
                Amf0Value::Utf8String("live".into()),
            ],
        }
        .into_raw_message(RtmpTimestamp::new(0), stream_id)
        .expect("publish encodes");
        let (_, events) = exchange(&mut session, &mut serializer, &mut deserializer, &publish);
        let request_id = match events.as_slice() {
            [ServerEvent::PublishStreamRequested { request_id, .. }] => *request_id,
            other => panic!("expected a publish request, got {other:?}"),
        };
        session
            .accept_request(request_id)
            .expect("publish is accepted");
        drain(&mut deserializer, &mut session, &mut Bytes::new());
        let mut handler = accept(handler, attempt, stream_id, "live", "camera-key").await;

        // The cue bytes travel untouched: the session raises the event and the
        // transport queues the raw payload for the packet source.
        let payload = crate::source::encode_cue(b"onCaption", b"hello");
        let script = RawMessage {
            timestamp: RtmpTimestamp::new(1_234),
            type_id: 18, // AMF0 data, matching RtmpMessage::Amf0Data
            message_stream_id: stream_id,
            data: payload.clone(),
        };
        let packet = serializer
            .encode(script, rtmpx::EncodeOptions::default())
            .expect("script data serializes");
        let mut input = Bytes::from(packet.to_vec());
        let mut sink = tokio::io::sink();

        process_session_input(
            &mut sink,
            &mut session,
            &mut handler,
            RtmpConfig::default(),
            &mut input,
        )
        .await
        .expect("script data is queued");
        let queued = reader.try_recv().expect("script data reached the queue");
        match queued {
            crate::source::IngressEvent::Script {
                timestamp,
                payload: body,
            } => {
                assert_eq!(timestamp, 1_234);
                assert_eq!(body, payload);
            }
            other => panic!("expected script event, got {other:?}"),
        }
        handler.on_unpublish(stream_id).expect("clean unpublish");
    }

    #[tokio::test]
    async fn small_messages_are_compacted_out_of_their_read_slab()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::domain::{Payload, PipelineBudget, Stage};
        let budget = PipelineBudget::new(PipelineBudget::MIN_LIMIT);
        let (mut handler, _attempt, _reader) = handler(nz::usize!(64 * 1024), 32 * 1024);
        handler.budget = Some(budget.clone());
        let slab = Payload::reserved(
            vec![7; READ_SLAB],
            budget.try_reserve(READ_SLAB, Stage::RtmpReceive)?,
        )
        .into_bytes();
        let small = handler
            .coalesce(rtmpx::Payload::from(slab.slice(0..100)))
            .map_err(String::from)?;
        let large = handler
            .coalesce(rtmpx::Payload::from(slab.slice(100..100 + COMPACT_BELOW)))
            .map_err(String::from)?;
        drop(slab);
        let overhead = std::mem::size_of::<IngressEvent>();
        // The large message still shares the slab; the small one owns a copy.
        assert_eq!(budget.used(), READ_SLAB + overhead + 100 + overhead);
        drop(large);
        assert_eq!(budget.used(), 100 + overhead);
        assert_eq!(small.as_ref(), &[7; 100]);
        drop(small);
        assert_eq!(budget.used(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn oversized_messages_fail_before_a_packet_is_queued() {
        let (mut handler, attempt, mut reader) = handler(nz::usize!(64), 4);
        handler = accept(handler, attempt, 1, "live", "camera").await;

        let media = ValidatedMedia::parse_audio(
            Bytes::from_static(&[0xaf, 0x01, b'1', b'2', b'3', b'4', b'5']),
            EnhancedValidationMode::Strict,
        )
        .expect("legacy AAC is valid");
        assert!(handler.on_audio(1, 0, media).await.is_err());
        match reader.recv().await {
            IngressEvent::Failed(_) => {}
            other => panic!("oversize ends as a failure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn framed_aac_is_discovered_by_the_native_packet_source() {
        let (mut handler, attempt, reader) = handler(nz::usize!(64 * 1024), 32 * 1024);
        handler = accept(handler, attempt, 3, "live", "aac").await;

        let mut sequence = vec![0xaf, 0];
        sequence.extend_from_slice(crate::mux::fixtures::AAC_EXTRADATA);
        let media =
            ValidatedMedia::parse_audio(Bytes::from(sequence), EnhancedValidationMode::Strict)
                .expect("AAC sequence header is valid");
        handler
            .on_audio(3, 0, media)
            .await
            .expect("AAC sequence header is queued");

        let mut frame = vec![0xaf, 1];
        frame.extend_from_slice(crate::mux::fixtures::AAC_FRAME);
        let media = ValidatedMedia::parse_audio(Bytes::from(frame), EnhancedValidationMode::Strict)
            .expect("AAC frame is valid");
        handler
            .on_audio(3, 21, media)
            .await
            .expect("AAC frame is queued");
        handler.on_unpublish(3).expect("clean unpublish");

        let meters = SessionMeters::new(ProcessMeters::default());
        let mut source =
            RtmpPacketSource::new(reader, InputLimits::permissive(), meters.source_view())
                .expect("RTMP source opens");
        let discovery = source
            .discover(DiscoveryLimits {
                maximum_probe_bytes: 64 * 1024,
                maximum_wall_time: Duration::from_secs(2),
            })
            .await
            .expect("framed AAC is discovered");
        assert_eq!(discovery.tracks.tracks()[0].codec, Codec::Aac);
        assert_eq!(
            discovery.tracks.tracks()[0].codec_extradata.as_bytes(),
            crate::mux::fixtures::AAC_EXTRADATA
        );
        let mut recovered = Vec::new();
        while source
            .fill(&mut recovered)
            .await
            .expect("framed AAC demuxes")
            .is_open()
        {}
        assert_eq!(recovered.len(), 1);
        assert_eq!(
            recovered[0].payload.as_bytes(),
            crate::mux::fixtures::AAC_FRAME
        );
        assert!(!matches!(
            recovered[0].payload.as_bytes(),
            [0xff, second, ..] if second & 0xf6 == 0xf0
        ));
    }

    #[test]
    fn configuration_requires_room_for_one_whole_message() {
        let config = RtmpConfig {
            maximum_queued_payload_bytes: nz::usize!(8),
            maximum_message_bytes: nz::usize!(16),
            ..RtmpConfig::default()
        };

        assert!(matches!(
            config.validate(),
            Err(TransportError::InvalidPublishRequest(_))
        ));
    }

    #[test]
    fn configuration_requires_reassembly_to_fit_one_message() {
        let config = RtmpConfig {
            maximum_reassembly_bytes: nz::usize!(8),
            maximum_message_bytes: nz::usize!(16),
            ..RtmpConfig::default()
        };

        assert!(matches!(
            config.validate(),
            Err(TransportError::InvalidPublishRequest(_))
        ));
    }
}
