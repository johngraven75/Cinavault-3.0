// CinaVault Premium — native CastV2 bridge for Chromecast.
//
// The bundled `castv2-client` npm package cannot run in a Tauri webview
// (it needs Node net/tls), so Chromecast is driven from the Rust backend:
// a blocking TLS connection to port 8009 carrying length-prefixed
// CastMessage protobuf frames.
//
// Trust model: Chromecasts present self-signed certificates, so the TLS
// verifier accepts any server certificate. The connection goes to a device
// on the local network identified by IP, no credentials are exchanged, and
// this matches the existing local-network casting trust model (same as DLNA).
// Each operation opens a fresh connection (CONNECT, then the command, then
// close); the receiver keeps the app running between connections, and the
// media session id is re-discovered with a media GET_STATUS each time, so
// no connection state is kept here.

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, Error as TlsError, SignatureScheme,
    StreamOwned,
};
use serde_json::Value as JsonValue;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Default Media Receiver app id.
pub const DEFAULT_MEDIA_RECEIVER_APP_ID: &str = "CC1AD845";

const NAMESPACE_CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
const NAMESPACE_RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
const NAMESPACE_MEDIA: &str = "urn:x-cast:com.google.cast.media";
const SENDER_ID: &str = "sender-0";
const RECEIVER_ID: &str = "receiver-0";
const CAST_PORT: u16 = 8009;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(8);

/// Accepts any server certificate: Chromecasts use self-signed device certs.
#[derive(Debug)]
struct AcceptAnyCertificate;

impl ServerCertVerifier for AcceptAnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::ECDSA_NISTP521_SHA512,
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::ED25519,
        ]
    }
}

static TLS_CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();

fn tls_config() -> Arc<ClientConfig> {
    TLS_CONFIG
        .get_or_init(|| {
            Arc::new(
                ClientConfig::builder()
                    .dangerous()
                    .with_custom_certificate_verifier(Arc::new(AcceptAnyCertificate))
                    .with_no_client_auth(),
            )
        })
        .clone()
}

/// One CastMessage (Cast channel protobuf).
#[derive(Debug, Clone, PartialEq)]
pub struct CastMessage {
    pub protocol_version: i32,
    pub source_id: String,
    pub destination_id: String,
    pub namespace: String,
    pub payload_type: i32,
    pub payload_utf8: String,
    pub payload_binary: Vec<u8>,
}

impl CastMessage {
    fn new(destination_id: &str, namespace: &str, payload_utf8: String) -> Self {
        Self {
            protocol_version: 0,
            source_id: SENDER_ID.to_string(),
            destination_id: destination_id.to_string(),
            namespace: namespace.to_string(),
            payload_type: 0,
            payload_utf8,
            payload_binary: Vec::new(),
        }
    }
}

fn encode_varint(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn encode_tag(field: u32, wire_type: u32, out: &mut Vec<u8>) {
    encode_varint(((field << 3) | wire_type) as u64, out);
}

fn encode_len_field(field: u32, bytes: &[u8], out: &mut Vec<u8>) {
    encode_tag(field, 2, out);
    encode_varint(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

/// Serialize a CastMessage to protobuf bytes (no length prefix).
pub fn encode_cast_message(message: &CastMessage) -> Vec<u8> {
    let mut out = Vec::new();
    if message.protocol_version != 0 {
        encode_tag(1, 0, &mut out);
        encode_varint(message.protocol_version as u64, &mut out);
    }
    encode_len_field(2, message.source_id.as_bytes(), &mut out);
    encode_len_field(3, message.destination_id.as_bytes(), &mut out);
    encode_len_field(4, message.namespace.as_bytes(), &mut out);
    if message.payload_type != 0 {
        encode_tag(5, 0, &mut out);
        encode_varint(message.payload_type as u64, &mut out);
    }
    if !message.payload_utf8.is_empty() {
        encode_len_field(6, message.payload_utf8.as_bytes(), &mut out);
    }
    if !message.payload_binary.is_empty() {
        encode_len_field(7, &message.payload_binary, &mut out);
    }
    out
}

fn decode_varint(bytes: &[u8], position: &mut usize) -> Result<u64, String> {
    let mut value: u64 = 0;
    let mut shift = 0;
    loop {
        let byte = *bytes
            .get(*position)
            .ok_or("truncated varint in CastMessage")?;
        *position += 1;
        value |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
        if shift > 63 {
            return Err("varint too long in CastMessage".to_string());
        }
    }
}

fn decode_len_field(bytes: &[u8], position: &mut usize) -> Result<Vec<u8>, String> {
    let length = decode_varint(bytes, position)? as usize;
    let end = *position + length;
    if end > bytes.len() {
        return Err("truncated length-delimited field in CastMessage".to_string());
    }
    let field = bytes[*position..end].to_vec();
    *position = end;
    Ok(field)
}

/// Parse protobuf bytes into a CastMessage. Unknown fields are skipped.
pub fn decode_cast_message(bytes: &[u8]) -> Result<CastMessage, String> {
    let mut message = CastMessage {
        protocol_version: 0,
        source_id: String::new(),
        destination_id: String::new(),
        namespace: String::new(),
        payload_type: 0,
        payload_utf8: String::new(),
        payload_binary: Vec::new(),
    };
    let mut position = 0;
    while position < bytes.len() {
        let tag = decode_varint(bytes, &mut position)?;
        let field = (tag >> 3) as u32;
        let wire_type = (tag & 0x7) as u32;
        match (field, wire_type) {
            (1, 0) => message.protocol_version = decode_varint(bytes, &mut position)? as i32,
            (2, 2) => {
                message.source_id =
                    String::from_utf8(decode_len_field(bytes, &mut position)?).map_err(|e| e.to_string())?
            }
            (3, 2) => {
                message.destination_id =
                    String::from_utf8(decode_len_field(bytes, &mut position)?).map_err(|e| e.to_string())?
            }
            (4, 2) => {
                message.namespace =
                    String::from_utf8(decode_len_field(bytes, &mut position)?).map_err(|e| e.to_string())?
            }
            (5, 0) => message.payload_type = decode_varint(bytes, &mut position)? as i32,
            (6, 2) => {
                message.payload_utf8 =
                    String::from_utf8(decode_len_field(bytes, &mut position)?).map_err(|e| e.to_string())?
            }
            (7, 2) => message.payload_binary = decode_len_field(bytes, &mut position)?,
            (_, 0) => {
                decode_varint(bytes, &mut position)?;
            }
            (_, 2) => {
                decode_len_field(bytes, &mut position)?;
            }
            (_, 1) => {
                position += 8;
                if position > bytes.len() {
                    return Err("truncated 64-bit field in CastMessage".to_string());
                }
            }
            (_, 5) => {
                position += 4;
                if position > bytes.len() {
                    return Err("truncated 32-bit field in CastMessage".to_string());
                }
            }
            _ => return Err(format!("unsupported wire type {wire_type} in CastMessage")),
        }
    }
    Ok(message)
}

/// Prefix protobuf bytes with the 4-byte big-endian frame length.
fn frame_message(message: &CastMessage) -> Vec<u8> {
    let payload = encode_cast_message(message);
    let mut framed = Vec::with_capacity(4 + payload.len());
    framed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    framed.extend_from_slice(&payload);
    framed
}

/// A single TLS connection to one Chromecast.
pub struct CastConnection {
    stream: StreamOwned<ClientConnection, TcpStream>,
    next_request_id: u32,
}

impl CastConnection {
    /// Open the TLS connection and send the tp.connection CONNECT handshake.
    pub fn connect(ip: IpAddr) -> Result<Self, String> {
        let socket = TcpStream::connect_timeout(&SocketAddr::new(ip, CAST_PORT), CONNECT_TIMEOUT)
            .map_err(|e| format!("Chromecast at {ip} is not reachable on port {CAST_PORT}: {e}"))?;
        socket
            .set_read_timeout(Some(IO_TIMEOUT))
            .map_err(|e| e.to_string())?;
        socket
            .set_write_timeout(Some(IO_TIMEOUT))
            .map_err(|e| e.to_string())?;
        let server_name = ServerName::IpAddress(ip.into());
        let connection = ClientConnection::new(tls_config(), server_name)
            .map_err(|e| format!("Chromecast TLS handshake failed: {e}"))?;
        let mut connection = Self {
            stream: StreamOwned::new(connection, socket),
            next_request_id: 1,
        };
        connection.send_json(
            RECEIVER_ID,
            NAMESPACE_CONNECTION,
            serde_json::json!({ "type": "CONNECT" }),
        )?;
        Ok(connection)
    }

    fn request_id(&mut self) -> u32 {
        let id = self.next_request_id;
        self.next_request_id += 1;
        id
    }

    fn send_json(
        &mut self,
        destination_id: &str,
        namespace: &str,
        payload: JsonValue,
    ) -> Result<(), String> {
        let message = CastMessage::new(destination_id, namespace, payload.to_string());
        let framed = frame_message(&message);
        self.stream
            .write_all(&framed)
            .map_err(|e| format!("failed to send Cast message: {e}"))?;
        self.stream
            .flush()
            .map_err(|e| format!("failed to flush Cast message: {e}"))?;
        Ok(())
    }

    fn recv(&mut self) -> Result<CastMessage, String> {
        let mut length_bytes = [0_u8; 4];
        self.stream
            .read_exact(&mut length_bytes)
            .map_err(|e| format!("failed to read Cast frame length: {e}"))?;
        let length = u32::from_be_bytes(length_bytes) as usize;
        if length == 0 || length > 1024 * 1024 {
            return Err(format!("implausible Cast frame length {length}"));
        }
        let mut payload = vec![0_u8; length];
        self.stream
            .read_exact(&mut payload)
            .map_err(|e| format!("failed to read Cast frame: {e}"))?;
        decode_cast_message(&payload)
    }

    /// Read messages until `wanted` returns Some(value) or the deadline passes.
    fn wait_for<T>(
        &mut self,
        deadline: Instant,
        wanted: impl Fn(&CastMessage) -> Option<T>,
    ) -> Result<T, String> {
        loop {
            if Instant::now() > deadline {
                return Err("Chromecast did not respond in time".to_string());
            }
            let message = self.recv()?;
            if let Some(value) = wanted(&message) {
                return Ok(value);
            }
        }
    }

    fn payload_json(message: &CastMessage) -> Option<JsonValue> {
        serde_json::from_str(&message.payload_utf8).ok()
    }

    /// Ask the receiver for its status; returns the parsed RECEIVER_STATUS payload.
    fn receiver_status(&mut self) -> Result<JsonValue, String> {
        let request_id = self.request_id();
        self.send_json(
            RECEIVER_ID,
            NAMESPACE_RECEIVER,
            serde_json::json!({ "type": "GET_STATUS", "requestId": request_id }),
        )?;
        let deadline = Instant::now() + IO_TIMEOUT;
        self.wait_for(deadline, |message| {
            if message.namespace != NAMESPACE_RECEIVER {
                return None;
            }
            let payload = Self::payload_json(message)?;
            if payload.get("type").and_then(|t| t.as_str()) == Some("RECEIVER_STATUS") {
                Some(payload)
            } else {
                None
            }
        })
    }

    /// Find the transport id of a running app, if any.
    fn running_transport_id(status: &JsonValue, app_id: &str) -> Option<String> {
        status
            .get("status")?
            .get("applications")?
            .as_array()?
            .iter()
            .find(|app| app.get("appId").and_then(|a| a.as_str()) == Some(app_id))
            .and_then(|app| app.get("transportId"))
            .and_then(|t| t.as_str())
            .map(|t| t.to_string())
    }

    /// Launch the app and wait until the receiver reports it running.
    fn launch(&mut self, app_id: &str) -> Result<String, String> {
        let request_id = self.request_id();
        self.send_json(
            RECEIVER_ID,
            NAMESPACE_RECEIVER,
            serde_json::json!({ "type": "LAUNCH", "appId": app_id, "requestId": request_id }),
        )?;
        let deadline = Instant::now() + IO_TIMEOUT;
        self.wait_for(deadline, |message| {
            if message.namespace != NAMESPACE_RECEIVER {
                return None;
            }
            let payload = Self::payload_json(message)?;
            if payload.get("type").and_then(|t| t.as_str()) != Some("RECEIVER_STATUS") {
                return None;
            }
            Self::running_transport_id(&payload, app_id)
        })
    }

    /// Ensure the media receiver is running and connected; returns its transport id.
    fn ensure_receiver(&mut self) -> Result<String, String> {
        let status = self.receiver_status()?;
        if let Some(transport_id) =
            Self::running_transport_id(&status, DEFAULT_MEDIA_RECEIVER_APP_ID)
        {
            self.send_json(
                &transport_id,
                NAMESPACE_CONNECTION,
                serde_json::json!({ "type": "CONNECT" }),
            )?;
            return Ok(transport_id);
        }
        let transport_id = self.launch(DEFAULT_MEDIA_RECEIVER_APP_ID)?;
        self.send_json(
            &transport_id,
            NAMESPACE_CONNECTION,
            serde_json::json!({ "type": "CONNECT" }),
        )?;
        Ok(transport_id)
    }

    /// Ask the media namespace for its status; returns (media_session_id, player_state).
    fn media_status(&mut self, transport_id: &str) -> Result<(i64, String), String> {
        let request_id = self.request_id();
        self.send_json(
            transport_id,
            NAMESPACE_MEDIA,
            serde_json::json!({ "type": "GET_STATUS", "requestId": request_id }),
        )?;
        let deadline = Instant::now() + IO_TIMEOUT;
        self.wait_for(deadline, |message| {
            if message.namespace != NAMESPACE_MEDIA {
                return None;
            }
            let payload = Self::payload_json(message)?;
            if payload.get("type").and_then(|t| t.as_str()) != Some("MEDIA_STATUS") {
                return None;
            }
            let first = payload.get("status")?.as_array()?.first()?;
            let media_session_id = first.get("mediaSessionId")?.as_i64()?;
            let player_state = first
                .get("playerState")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            Some((media_session_id, player_state))
        })
    }
}

/// Load media on a Chromecast and wait until it reports a media session.
pub fn load_media(
    ip: IpAddr,
    media_url: &str,
    title: &str,
    content_type: &str,
    poster_url: Option<&str>,
    start_time: f64,
) -> Result<String, String> {
    let mut connection = CastConnection::connect(ip)?;
    let transport_id = connection.ensure_receiver()?;
    let request_id = connection.request_id();
    let mut metadata = serde_json::json!({
        "metadataType": 0,
        "title": title,
    });
    if let Some(poster) = poster_url.filter(|url| !url.is_empty()) {
        metadata["images"] = serde_json::json!([{ "url": poster }]);
    }
    connection.send_json(
        &transport_id,
        NAMESPACE_MEDIA,
        serde_json::json!({
            "type": "LOAD",
            "requestId": request_id,
            "media": {
                "contentId": media_url,
                "contentType": content_type,
                "streamType": "BUFFERED",
                "metadata": metadata,
            },
            "autoplay": true,
            "currentTime": start_time.max(0.0),
        }),
    )?;
    let deadline = Instant::now() + IO_TIMEOUT;
    let (_media_session_id, player_state) =
        connection.wait_for(deadline, |message| {
            if message.namespace != NAMESPACE_MEDIA {
                return None;
            }
            let payload = CastConnection::payload_json(message)?;
            if payload.get("type").and_then(|t| t.as_str()) != Some("MEDIA_STATUS") {
                return None;
            }
            let first = payload.get("status")?.as_array()?.first()?;
            let media_session_id = first.get("mediaSessionId")?.as_i64()?;
            let player_state = first
                .get("playerState")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            Some((media_session_id, player_state))
        })?;
    Ok(format!(
        "Casting started on Chromecast {ip} (player state: {player_state})"
    ))
}

/// Send one media-namespace control message (PLAY, PAUSE, SEEK, STOP).
/// Re-discovers the running receiver and media session first.
fn media_control(
    ip: IpAddr,
    build_payload: impl Fn(i64, u32) -> JsonValue,
) -> Result<(), String> {
    let mut connection = CastConnection::connect(ip)?;
    let transport_id = connection.ensure_receiver()?;
    let (media_session_id, _player_state) = connection.media_status(&transport_id)?;
    let request_id = connection.request_id();
    let payload = build_payload(media_session_id, request_id);
    connection.send_json(&transport_id, NAMESPACE_MEDIA, payload)?;
    Ok(())
}

/// Play or pause the active Chromecast session.
pub fn set_playing(ip: IpAddr, paused: bool) -> Result<(), String> {
    let message_type = if paused { "PAUSE" } else { "PLAY" };
    media_control(ip, |media_session_id, request_id| {
        serde_json::json!({
            "type": message_type,
            "mediaSessionId": media_session_id,
            "requestId": request_id,
        })
    })
}

/// Seek the active Chromecast session to `time_seconds`.
pub fn seek(ip: IpAddr, time_seconds: f64) -> Result<(), String> {
    media_control(ip, |media_session_id, request_id| {
        serde_json::json!({
            "type": "SEEK",
            "currentTime": time_seconds.max(0.0),
            "mediaSessionId": media_session_id,
            "requestId": request_id,
        })
    })
}

/// Stop the active Chromecast session (best-effort: errors are returned to the caller).
pub fn stop(ip: IpAddr) -> Result<(), String> {
    media_control(ip, |media_session_id, request_id| {
        serde_json::json!({
            "type": "STOP",
            "mediaSessionId": media_session_id,
            "requestId": request_id,
        })
    })
}

/// Set the Chromecast device volume (0.0–1.0) via the receiver namespace.
pub fn set_volume(ip: IpAddr, level: f64) -> Result<(), String> {
    let mut connection = CastConnection::connect(ip)?;
    let request_id = connection.request_id();
    connection.send_json(
        RECEIVER_ID,
        NAMESPACE_RECEIVER,
        serde_json::json!({
            "type": "SET_VOLUME",
            "volume": { "level": level.clamp(0.0, 1.0) },
            "requestId": request_id,
        }),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_round_trips_boundaries() {
        for value in [0_u64, 1, 127, 128, 300, 16_383, 16_384, u32::MAX as u64, u64::MAX] {
            let mut encoded = Vec::new();
            encode_varint(value, &mut encoded);
            let mut position = 0;
            assert_eq!(decode_varint(&encoded, &mut position).unwrap(), value);
            assert_eq!(position, encoded.len());
        }
    }

    #[test]
    fn cast_message_round_trips_all_fields() {
        let message = CastMessage {
            protocol_version: 0,
            source_id: "sender-0".to_string(),
            destination_id: "receiver-0".to_string(),
            namespace: NAMESPACE_RECEIVER.to_string(),
            payload_type: 0,
            payload_utf8: "{\"type\":\"GET_STATUS\",\"requestId\":1}".to_string(),
            payload_binary: Vec::new(),
        };
        let decoded = decode_cast_message(&encode_cast_message(&message)).unwrap();
        assert_eq!(decoded, message);
    }

    #[test]
    fn cast_message_decode_skips_unknown_fields() {
        let mut bytes = encode_cast_message(&CastMessage::new(
            RECEIVER_ID,
            NAMESPACE_RECEIVER,
            "{\"type\":\"PING\"}".to_string(),
        ));
        // Unknown varint field 15 and unknown length-delimited field 16.
        encode_tag(15, 0, &mut bytes);
        encode_varint(42, &mut bytes);
        encode_len_field(16, b"ignored", &mut bytes);
        let decoded = decode_cast_message(&bytes).unwrap();
        assert_eq!(decoded.payload_utf8, "{\"type\":\"PING\"}");
    }

    #[test]
    fn frame_message_prefixes_big_endian_length() {
        let message = CastMessage::new(RECEIVER_ID, NAMESPACE_CONNECTION, "{\"type\":\"CONNECT\"}".to_string());
        let framed = frame_message(&message);
        let length = u32::from_be_bytes(framed[0..4].try_into().unwrap()) as usize;
        assert_eq!(length, framed.len() - 4);
        assert_eq!(decode_cast_message(&framed[4..]).unwrap(), message);
    }

    #[test]
    fn running_transport_id_finds_the_media_receiver() {
        let status = serde_json::json!({
            "type": "RECEIVER_STATUS",
            "status": {
                "applications": [
                    { "appId": "CC1AD845", "transportId": "transport-1" },
                    { "appId": "OTHER", "transportId": "transport-2" },
                ],
            },
        });
        assert_eq!(
            CastConnection::running_transport_id(&status, "CC1AD845").as_deref(),
            Some("transport-1")
        );
        assert_eq!(
            CastConnection::running_transport_id(&status, "MISSING"),
            None
        );
    }

    #[test]
    fn decode_rejects_truncated_frames() {
        let bytes = encode_cast_message(&CastMessage::new(
            RECEIVER_ID,
            NAMESPACE_RECEIVER,
            "{\"type\":\"PING\"}".to_string(),
        ));
        let truncated = &bytes[..bytes.len() - 3];
        assert!(decode_cast_message(truncated).is_err());
    }
}
