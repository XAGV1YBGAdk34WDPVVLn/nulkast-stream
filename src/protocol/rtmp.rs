//! Pure-Rust RTMP / RTMPS (TLS via Windows Schannel / native-tls) publisher
//! using `rml_rtmp` for standards-compliant Twitch ingest publishing.

use anyhow::{anyhow, bail, Context, Result};
use bytes::Bytes;
use native_tls::{TlsConnector, TlsStream};
use rml_rtmp::handshake::{Handshake, HandshakeProcessResult, PeerType};
use rml_rtmp::sessions::{
    ClientSession, ClientSessionConfig, ClientSessionEvent, ClientSessionResult, PublishRequestType,
    StreamMetadata,
};
use rml_rtmp::time::RtmpTimestamp;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtmpEndpoint {
    pub use_tls: bool,
    pub host: String,
    pub port: u16,
    pub app: String,
}

impl RtmpEndpoint {
    /// Parse `rtmps://host:443/app` or `rtmp://host:1935/app`.
    pub fn parse(url: &str) -> Result<Self> {
        let trimmed = url.trim().trim_end_matches('/');
        let (use_tls, rest, default_port) = if let Some(r) = trimmed.strip_prefix("rtmps://") {
            (true, r, 443u16)
        } else if let Some(r) = trimmed.strip_prefix("rtmp://") {
            (false, r, 1935u16)
        } else {
            bail!("Ingest URL must start with rtmps:// or rtmp://");
        };

        let (host_port, app) = match rest.split_once('/') {
            Some((hp, a)) if !a.is_empty() => (hp, a.to_string()),
            _ => (rest, "app".to_string()),
        };

        let (host, port) = match host_port.rsplit_once(':') {
            Some((h, p)) => (
                h.to_string(),
                p.parse::<u16>()
                    .with_context(|| format!("Invalid port in ingest URL: {p}"))?,
            ),
            None => (host_port.to_string(), default_port),
        };

        if host.is_empty() {
            bail!("Empty host in ingest URL");
        }

        Ok(Self {
            use_tls,
            host,
            port,
            app,
        })
    }
}

enum Transport {
    Plain(TcpStream),
    Tls(TlsStream<TcpStream>),
}

impl Transport {
    fn connect(ep: &RtmpEndpoint) -> Result<Self> {
        let addr = format!("{}:{}", ep.host, ep.port);
        let tcp = TcpStream::connect(&addr)
            .with_context(|| format!("Failed to connect TCP to {addr}"))?;
        let _ = tcp.set_nodelay(true);
        let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
        let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));

        if ep.use_tls {
            let connector = TlsConnector::new().context("Failed to initialize TLS connector")?;
            let tls = connector
                .connect(&ep.host, tcp)
                .with_context(|| format!("TLS handshake failed for {}", ep.host))?;
            Ok(Transport::Tls(tls))
        } else {
            Ok(Transport::Plain(tcp))
        }
    }

    fn set_nonblocking(&self, nonblocking: bool) {
        match self {
            Transport::Plain(s) => {
                let _ = s.set_nonblocking(nonblocking);
            }
            Transport::Tls(s) => {
                let _ = s.get_ref().set_nonblocking(nonblocking);
            }
        }
    }
}

impl Read for Transport {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Transport::Plain(s) => s.read(buf),
            Transport::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Transport {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Transport::Plain(s) => s.write(buf),
            Transport::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Transport::Plain(s) => s.flush(),
            Transport::Tls(s) => s.flush(),
        }
    }
}

pub struct RtmpPublisher {
    transport: Transport,
    session: ClientSession,
}

impl RtmpPublisher {
    pub fn connect_and_publish(
        ingest_url: &str,
        stream_key: &str,
        width: u32,
        height: u32,
        fps: u32,
        video_bitrate_kbps: u32,
        audio_bitrate_kbps: u32,
    ) -> Result<Self> {
        if stream_key.trim().is_empty() {
            bail!("Stream key is empty");
        }

        let endpoint = RtmpEndpoint::parse(ingest_url)?;
        let mut transport = Transport::connect(&endpoint)?;

        // 1. RTMP Handshake (C0+C1 -> S0+S1+S2 -> C2)
        let mut handshake = Handshake::new(PeerType::Client);
        let c0_c1 = handshake
            .generate_outbound_p0_and_p1()
            .map_err(|e| anyhow!("RTMP handshake init failed: {e:?}"))?;
        transport.write_all(&c0_c1)?;
        transport.flush()?;

        let mut buf = [0u8; 4096];
        let remaining_after_handshake: Vec<u8> = loop {
            let n = transport.read(&mut buf)?;
            if n == 0 {
                bail!("Server closed connection during RTMP handshake");
            }
            match handshake
                .process_bytes(&buf[..n])
                .map_err(|e| anyhow!("RTMP handshake error: {e:?}"))?
            {
                HandshakeProcessResult::InProgress { response_bytes } => {
                    if !response_bytes.is_empty() {
                        transport.write_all(&response_bytes)?;
                        transport.flush()?;
                    }
                }
                HandshakeProcessResult::Completed {
                    response_bytes,
                    remaining_bytes,
                } => {
                    if !response_bytes.is_empty() {
                        transport.write_all(&response_bytes)?;
                        transport.flush()?;
                    }
                    break remaining_bytes;
                }
            }
        };

        // 2. RTMP Session: connect -> createStream -> publish
        let mut config = ClientSessionConfig::new();
        config.chunk_size = 4096;
        let (session, initial_results) = ClientSession::new(config)
            .map_err(|e| anyhow!("RTMP ClientSession init error: {e:?}"))?;

        let mut publisher = Self { transport, session };
        publisher.handle_results(initial_results)?;

        let conn_res = publisher
            .session
            .request_connection(endpoint.app.clone())
            .map_err(|e| anyhow!("RTMP connect request failed: {e:?}"))?;
        publisher.handle_results(vec![conn_res])?;

        if !remaining_after_handshake.is_empty() {
            let res = publisher
                .session
                .handle_input(&remaining_after_handshake)
                .map_err(|e| anyhow!("RTMP post-handshake input error: {e:?}"))?;
            publisher.handle_results(res)?;
        }

        // Drive state machine until PublishRequestAccepted
        let mut connected = false;
        let mut published = false;
        for _ in 0..64 {
            let n = publisher.transport.read(&mut buf)?;
            if n == 0 {
                bail!("Server closed connection before publish accepted");
            }
            let results = publisher
                .session
                .handle_input(&buf[..n])
                .map_err(|e| anyhow!("RTMP protocol error: {e:?}"))?;
            for res in results {
                match res {
                    ClientSessionResult::OutboundResponse(pkt) => {
                        publisher.transport.write_all(&pkt.bytes)?;
                    }
                    ClientSessionResult::RaisedEvent(ev) => match ev {
                        ClientSessionEvent::ConnectionRequestAccepted => {
                            connected = true;
                            let pub_res = publisher
                                .session
                                .request_publishing(
                                    stream_key.trim().to_string(),
                                    PublishRequestType::Live,
                                )
                                .map_err(|e| anyhow!("RTMP publish request error: {e:?}"))?;
                            publisher.handle_results(vec![pub_res])?;
                        }
                        ClientSessionEvent::ConnectionRequestRejected { description } => {
                            bail!("RTMP connection rejected: {description}");
                        }
                        ClientSessionEvent::PublishRequestAccepted => {
                            published = true;
                        }
                        ClientSessionEvent::UnhandleableAmf0Command { .. } => {}
                        _ => {}
                    },
                    ClientSessionResult::UnhandleableMessageReceived(_) => {}
                }
            }
            publisher.transport.flush()?;
            if published {
                break;
            }
        }

        if !connected || !published {
            bail!("Timed out waiting for Twitch RTMP publish acceptance (check Stream Key)");
        }

        // Send @setDataFrame / onMetaData
        let metadata = StreamMetadata {
            video_width: Some(width),
            video_height: Some(height),
            video_codec_id: Some(7), // FLV AVC / H.264
            video_frame_rate: Some(fps as f32),
            video_bitrate_kbps: Some(video_bitrate_kbps),
            audio_codec_id: Some(10), // FLV AAC
            audio_bitrate_kbps: Some(audio_bitrate_kbps),
            audio_sample_rate: Some(48_000),
            audio_channels: Some(2),
            audio_is_stereo: Some(true),
            encoder: Some("NulKast 0.1".to_string()),
        };
        let meta_res = publisher
            .session
            .publish_metadata(&metadata)
            .map_err(|e| anyhow!("RTMP metadata error: {e:?}"))?;
        publisher.handle_results(vec![meta_res])?;

        // Keep socket blocking for reliable TLS writes, with a short read timeout for server pings/acks
        match &publisher.transport {
            Transport::Plain(s) => {
                let _ = s.set_read_timeout(Some(Duration::from_millis(2)));
            }
            Transport::Tls(s) => {
                let _ = s.get_ref().set_read_timeout(Some(Duration::from_millis(2)));
            }
        }
        let _ = publisher.transport.flush();

        Ok(publisher)
    }

    /// Non-blocking drain of inbound Twitch server control messages (PingRequest,
    /// WindowAckSize, PeerBandwidth) so long streams never time out or stall.
    pub fn poll_server(&mut self) -> Result<()> {
        let mut buf = [0u8; 2048];
        self.transport.set_nonblocking(true);
        let read_res = self.transport.read(&mut buf);
        self.transport.set_nonblocking(false);

        match read_res {
            Ok(0) => bail!("Twitch ingest closed the connection"),
            Ok(n) => {
                let results = self
                    .session
                    .handle_input(&buf[..n])
                    .map_err(|e| anyhow!("RTMP server control error: {e:?}"))?;
                self.handle_results(results)?;
                self.transport.flush()?;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }

    pub fn send_video(&mut self, flv_tag: Vec<u8>, timestamp_ms: u32, can_be_dropped: bool) -> Result<usize> {
        let res = self
            .session
            .publish_video_data(
                Bytes::from(flv_tag),
                RtmpTimestamp::new(timestamp_ms),
                can_be_dropped,
            )
            .map_err(|e| anyhow!("RTMP video send error: {e:?}"))?;
        let n = self.handle_results(vec![res])?;
        self.transport.flush()?;
        Ok(n)
    }

    pub fn send_audio(&mut self, flv_tag: Vec<u8>, timestamp_ms: u32) -> Result<usize> {
        let res = self
            .session
            .publish_audio_data(
                Bytes::from(flv_tag),
                RtmpTimestamp::new(timestamp_ms),
                false,
            )
            .map_err(|e| anyhow!("RTMP audio send error: {e:?}"))?;
        let n = self.handle_results(vec![res])?;
        self.transport.flush()?;
        Ok(n)
    }

    fn handle_results(&mut self, results: Vec<ClientSessionResult>) -> Result<usize> {
        let mut total_bytes = 0usize;
        for res in results {
            if let ClientSessionResult::OutboundResponse(pkt) = res {
                total_bytes += pkt.bytes.len();
                self.transport.write_all(&pkt.bytes)?;
            }
        }
        Ok(total_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_twitch_rtmps_and_rtmp_urls() {
        let ep = RtmpEndpoint::parse("rtmps://ingest.global-contribute.live-video.net:443/app")
            .unwrap();
        assert!(ep.use_tls);
        assert_eq!(ep.host, "ingest.global-contribute.live-video.net");
        assert_eq!(ep.port, 443);
        assert_eq!(ep.app, "app");

        let ep2 = RtmpEndpoint::parse("rtmp://live.twitch.tv/app/").unwrap();
        assert!(!ep2.use_tls);
        assert_eq!(ep2.host, "live.twitch.tv");
        assert_eq!(ep2.port, 1935);
        assert_eq!(ep2.app, "app");
    }

    #[test]
    fn rejects_invalid_scheme() {
        assert!(RtmpEndpoint::parse("https://twitch.tv/app").is_err());
    }
}
