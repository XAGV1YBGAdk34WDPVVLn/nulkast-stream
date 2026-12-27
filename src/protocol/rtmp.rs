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
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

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
    fn connect(ep: &RtmpEndpoint) -> Result<(Self, Option<SocketAddr>, f64, f64)> {
        let addr = format!("{}:{}", ep.host, ep.port);
        let t_tcp = Instant::now();
        let addrs: Vec<SocketAddr> = addr
            .to_socket_addrs()
            .with_context(|| format!("Failed to resolve DNS for {addr}"))?
            .collect();
        if addrs.is_empty() {
            bail!("DNS returned no addresses for {addr}");
        }
        let mut last_err = None;
        let mut tcp_opt = None;
        for sock_addr in addrs {
            match TcpStream::connect_timeout(&sock_addr, Duration::from_secs(4)) {
                Ok(s) => {
                    tcp_opt = Some(s);
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                }
            }
        }
        let tcp = match tcp_opt {
            Some(s) => s,
            None => {
                let err = last_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "no reachable address".to_string());
                bail!("Failed to connect TCP to {addr} within 4s: {err}");
            }
        };
        let tcp_ms = t_tcp.elapsed().as_secs_f64() * 1000.0;
        let peer_addr = tcp.peer_addr().ok();
        let _ = tcp.set_nodelay(true);
        let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
        let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawSocket;
            use windows::Win32::Networking::WinSock::{
                setsockopt, SOCKET, SOL_SOCKET, SO_RCVBUF, SO_SNDBUF,
            };
            let sock = SOCKET(tcp.as_raw_socket() as usize);
            let sndbuf: i32 = 512 * 1024;
            let rcvbuf: i32 = 256 * 1024;
            unsafe {
                let snd_bytes = std::slice::from_raw_parts(
                    &sndbuf as *const i32 as *const u8,
                    std::mem::size_of::<i32>(),
                );
                let rcv_bytes = std::slice::from_raw_parts(
                    &rcvbuf as *const i32 as *const u8,
                    std::mem::size_of::<i32>(),
                );
                let _ = setsockopt(sock, SOL_SOCKET, SO_SNDBUF, Some(snd_bytes));
                let _ = setsockopt(sock, SOL_SOCKET, SO_RCVBUF, Some(rcv_bytes));
            }
        }

        if ep.use_tls {
            let t_tls = Instant::now();
            let connector = TlsConnector::new().context("Failed to initialize TLS connector")?;
            let tls = connector
                .connect(&ep.host, tcp)
                .with_context(|| format!("TLS handshake failed for {}", ep.host))?;
            let tls_ms = t_tls.elapsed().as_secs_f64() * 1000.0;
            Ok((Transport::Tls(tls), peer_addr, tcp_ms, tls_ms))
        } else {
            Ok((Transport::Plain(tcp), peer_addr, tcp_ms, 0.0))
        }
    }

    /// Peek the underlying TCP socket without switching `TlsStream` to non-blocking
    /// during `TlsStream::read`, preventing partial TLS record `WouldBlock` corruption.
    /// Returns:
    ///   - `Ok(Some(true))` if at least 1 byte is ready to read
    ///   - `Ok(Some(false))` if no bytes are currently waiting
    ///   - `Ok(None)` if the peer closed the connection (EOF)
    fn has_readable_bytes(&self) -> std::io::Result<Option<bool>> {
        let tcp = match self {
            Transport::Plain(s) => s,
            Transport::Tls(s) => s.get_ref(),
        };
        let mut probe = [0u8; 1];
        tcp.set_nonblocking(true)?;
        let res = tcp.peek(&mut probe);
        let _ = tcp.set_nonblocking(false);

        match res {
            Ok(0) => Ok(None),
            Ok(_) => Ok(Some(true)),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(Some(false)),
            Err(e) => Err(e),
        }
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) {
        match self {
            Transport::Plain(s) => {
                let _ = s.set_read_timeout(timeout);
            }
            Transport::Tls(s) => {
                let _ = s.get_ref().set_read_timeout(timeout);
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
        let (mut transport, peer_addr, tcp_ms, tls_ms) = Transport::connect(&endpoint)?;
        let t_rtmp = Instant::now();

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
        publisher.handle_results(&initial_results)?;

        let conn_res = publisher
            .session
            .request_connection(endpoint.app.clone())
            .map_err(|e| anyhow!("RTMP connect request failed: {e:?}"))?;
        publisher.handle_results(std::slice::from_ref(&conn_res))?;

        if !remaining_after_handshake.is_empty() {
            let res = publisher
                .session
                .handle_input(&remaining_after_handshake)
                .map_err(|e| anyhow!("RTMP post-handshake input error: {e:?}"))?;
            publisher.handle_results(&res)?;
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
                            publisher.handle_results(std::slice::from_ref(&pub_res))?;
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
            encoder: Some(format!("NulKast {}", env!("CARGO_PKG_VERSION"))),
        };
        let meta_res = publisher
            .session
            .publish_metadata(&metadata)
            .map_err(|e| anyhow!("RTMP metadata error: {e:?}"))?;
        publisher.handle_results(std::slice::from_ref(&meta_res))?;

        // Keep socket blocking with a 100ms read timeout so a started TLS record completes quickly
        publisher.transport.set_read_timeout(Some(Duration::from_millis(100)));
        let _ = publisher.transport.flush();

        let rtmp_pub_ms = t_rtmp.elapsed().as_secs_f64() * 1000.0;
        let proto = if endpoint.use_tls { "RTMPS" } else { "RTMP" };
        let peer_str = peer_addr
            .map(|a| a.to_string())
            .unwrap_or_else(|| format!("{}:{}", endpoint.host, endpoint.port));
        tracing::info!(
            "{proto} connected to {} ({peer_str}): tcp={tcp_ms:.1}ms, tls={tls_ms:.1}ms, rtmp_pub={rtmp_pub_ms:.1}ms",
            endpoint.host
        );

        Ok(publisher)
    }

    /// Safely drain inbound Twitch server control messages (PingRequest,
    /// WindowAckSize, PeerBandwidth) without interrupting TLS record framing.
    pub fn poll_server(&mut self) -> Result<()> {
        let mut buf = [0u8; 2048];
        for _ in 0..8 {
            match self.transport.has_readable_bytes()? {
                Some(false) => break,
                None => bail!("Twitch ingest closed the connection"),
                Some(true) => {
                    let n = match self.transport.read(&mut buf) {
                        Ok(0) => bail!("Twitch ingest closed the connection"),
                        Ok(n) => n,
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                            ) =>
                        {
                            break;
                        }
                        Err(e) => return Err(e.into()),
                    };
                    let results = self
                        .session
                        .handle_input(&buf[..n])
                        .map_err(|e| anyhow!("RTMP server control error: {e:?}"))?;
                    self.handle_results(&results)?;
                    self.transport.flush()?;
                }
            }
        }
        Ok(())
    }

    pub fn send_video(&mut self, flv_tag: Bytes, timestamp_ms: u32, can_be_dropped: bool) -> Result<usize> {
        let res = self
            .session
            .publish_video_data(
                flv_tag,
                RtmpTimestamp::new(timestamp_ms),
                can_be_dropped,
            )
            .map_err(|e| anyhow!("RTMP video send error: {e:?}"))?;
        let n = self.handle_results(std::slice::from_ref(&res))?;
        self.transport.flush()?;
        Ok(n)
    }

    pub fn send_audio(&mut self, flv_tag: Bytes, timestamp_ms: u32) -> Result<usize> {
        let res = self
            .session
            .publish_audio_data(
                flv_tag,
                RtmpTimestamp::new(timestamp_ms),
                false,
            )
            .map_err(|e| anyhow!("RTMP audio send error: {e:?}"))?;
        let n = self.handle_results(std::slice::from_ref(&res))?;
        self.transport.flush()?;
        Ok(n)
    }

    /// Send RTMP FCUnpublish / deleteStream cleanly before closing the socket.
    pub fn disconnect_cleanly(&mut self) {
        if let Ok(results) = self.session.stop_publishing() {
            let _ = self.handle_results(&results);
            let _ = self.transport.flush();
        }
    }

    fn handle_results(&mut self, results: &[ClientSessionResult]) -> Result<usize> {
        let mut total_bytes = 0usize;
        for res in results {
            match res {
                ClientSessionResult::OutboundResponse(pkt) => {
                    total_bytes += pkt.bytes.len();
                    self.transport.write_all(&pkt.bytes)?;
                }
                ClientSessionResult::RaisedEvent(ev) => match ev {
                    ClientSessionEvent::ConnectionRequestRejected { description } => {
                        tracing::warn!("RTMP server rejected connection: {description}");
                    }
                    ClientSessionEvent::AcknowledgementReceived { bytes_received } => {
                        tracing::debug!("RTMP server ack: bytes_received={bytes_received}");
                    }
                    ClientSessionEvent::UnhandleableAmf0Command { command_name, .. } => {
                        tracing::debug!("RTMP server AMF0 command: {command_name}");
                    }
                    other => {
                        tracing::info!("RTMP server event: {other:?}");
                    }
                },
                ClientSessionResult::UnhandleableMessageReceived(msg) => {
                    tracing::debug!("RTMP unhandleable server message: {msg:?}");
                }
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

    #[test]
    fn publishes_video_and_audio_to_local_rtmp_server() {
        use rml_rtmp::sessions::{ServerSession, ServerSessionConfig, ServerSessionEvent, ServerSessionResult};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();

        let server_thread = thread::spawn(move || -> (bool, bool, usize, usize) {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut hs = Handshake::new(PeerType::Server);
            let mut buf = [0u8; 4096];

            let remaining = loop {
                let n = stream.read(&mut buf).expect("hs read");
                assert!(n > 0, "unexpected EOF during server handshake");
                match hs.process_bytes(&buf[..n]).expect("hs process") {
                    HandshakeProcessResult::InProgress { response_bytes } => {
                        if !response_bytes.is_empty() {
                            stream.write_all(&response_bytes).unwrap();
                            stream.flush().unwrap();
                        }
                    }
                    HandshakeProcessResult::Completed {
                        response_bytes,
                        remaining_bytes,
                    } => {
                        if !response_bytes.is_empty() {
                            stream.write_all(&response_bytes).unwrap();
                            stream.flush().unwrap();
                        }
                        break remaining_bytes;
                    }
                }
            };

            let (mut server, init_res) =
                ServerSession::new(ServerSessionConfig::new()).expect("server session");
            let handle_out = |s: &mut ServerSession,
                              sock: &mut TcpStream,
                              results: Vec<ServerSessionResult>,
                              got_meta: &mut bool,
                              got_publish: &mut bool,
                              video_pkts: &mut usize,
                              audio_pkts: &mut usize| {
                for r in results {
                    match r {
                        ServerSessionResult::OutboundResponse(pkt) => {
                            sock.write_all(&pkt.bytes).unwrap();
                        }
                        ServerSessionResult::RaisedEvent(ev) => match ev {
                            ServerSessionEvent::ConnectionRequested { request_id, .. } => {
                                for r2 in s.accept_request(request_id).unwrap() {
                                    if let ServerSessionResult::OutboundResponse(p) = r2 {
                                        sock.write_all(&p.bytes).unwrap();
                                    }
                                }
                            }
                            ServerSessionEvent::PublishStreamRequested { request_id, .. } => {
                                *got_publish = true;
                                for r2 in s.accept_request(request_id).unwrap() {
                                    if let ServerSessionResult::OutboundResponse(p) = r2 {
                                        sock.write_all(&p.bytes).unwrap();
                                    }
                                }
                            }
                            ServerSessionEvent::StreamMetadataChanged { .. } => {
                                *got_meta = true;
                            }
                            ServerSessionEvent::VideoDataReceived { .. } => {
                                *video_pkts += 1;
                            }
                            ServerSessionEvent::AudioDataReceived { .. } => {
                                *audio_pkts += 1;
                            }
                            _ => {}
                        },
                        ServerSessionResult::UnhandleableMessageReceived(_) => {}
                    }
                }
                sock.flush().unwrap();
            };

            let mut got_meta = false;
            let mut got_publish = false;
            let mut video_pkts = 0usize;
            let mut audio_pkts = 0usize;

            handle_out(
                &mut server,
                &mut stream,
                init_res,
                &mut got_meta,
                &mut got_publish,
                &mut video_pkts,
                &mut audio_pkts,
            );
            if !remaining.is_empty() {
                let res = server.handle_input(&remaining).unwrap();
                handle_out(
                    &mut server,
                    &mut stream,
                    res,
                    &mut got_meta,
                    &mut got_publish,
                    &mut video_pkts,
                    &mut audio_pkts,
                );
            }

            while video_pkts < 2 || audio_pkts < 2 {
                let n = stream.read(&mut buf).expect("session read");
                if n == 0 {
                    break;
                }
                let res = server.handle_input(&buf[..n]).unwrap();
                handle_out(
                    &mut server,
                    &mut stream,
                    res,
                    &mut got_meta,
                    &mut got_publish,
                    &mut video_pkts,
                    &mut audio_pkts,
                );
            }

            (got_publish, got_meta, video_pkts, audio_pkts)
        });

        let url = format!("rtmp://127.0.0.1:{port}/app");
        let mut pub_client =
            RtmpPublisher::connect_and_publish(&url, "live_test_key", 1280, 720, 60, 4500, 160)
                .expect("connect and publish");

        pub_client.poll_server().expect("poll_server idle");

        let v_seq = Bytes::from_static(&[0x17, 0x00, 0x00, 0x00, 0x00, 0x01, 0x64, 0x00, 0x2A, 0xFF, 0xE1]);
        let v_idr = Bytes::from_static(&[0x17, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x65, 0x88]);
        let a_seq = Bytes::from_static(&[0xAF, 0x00, 0x11, 0x90]);
        let a_raw = Bytes::from_static(&[0xAF, 0x01, 0xDE, 0xAD, 0xBE, 0xEF]);

        pub_client.send_video(v_seq, 0, false).unwrap();
        pub_client.send_audio(a_seq, 0).unwrap();
        pub_client.send_video(v_idr, 16, false).unwrap();
        pub_client.send_audio(a_raw, 21).unwrap();
        pub_client.poll_server().expect("poll_server after send");
        pub_client.disconnect_cleanly();

        let (got_publish, got_meta, video_pkts, audio_pkts) = server_thread.join().unwrap();
        assert!(got_publish, "server never received publish request");
        assert!(got_meta, "server never received metadata");
        assert_eq!(video_pkts, 2);
        assert_eq!(audio_pkts, 2);
    }
}
