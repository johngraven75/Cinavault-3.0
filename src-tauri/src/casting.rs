// CinaVault Premium — casting discovery and playback (DLNA, Chromecast, AirPlay).
//
// Discovery runs SSDP (MediaRenderer) and mDNS (_googlecast / _airplay) in
// parallel. SSDP responses are enriched by fetching the renderer's device
// description XML, which yields the friendly name and the AVTransport /
// RenderingControl control URLs that DLNA playback needs; mDNS responses are
// parsed for real instance names, ports and TXT records instead of assuming
// them from the source address.
//
// Playback:
//   - AirPlay: HTTP /play (as before).
//   - DLNA / Smart View: SOAP SetAVTransportURI + Play against the renderer's
//     AVTransport control URL, with Pause / Stop / Seek / volume on the
//     control URLs. Disconnect sends a best-effort Stop.
//   - Chromecast: native CastV2 bridge in `castv2` (the npm castv2-client
//     cannot run in a Tauri webview). Disconnect sends a best-effort STOP.
//
// No physical device is available in CI, so the wire code is covered by
// contract tests only for its pure parts (XML / SOAP / DIDL-Lite builders,
// mDNS packet parsing, time formatting); live-device behaviour is reported
// as unverified in the PR body.

use crate::castv2;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CastingDeviceType {
    Chromecast,
    Airplay,
    Smartview,
    Dlna,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CastingConnectionState {
    Available,
    Connecting,
    Connected,
    Disconnecting,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CastingDevice {
    pub id: String,
    pub name: String,
    pub address: Option<String>,
    pub port: Option<u16>,
    #[serde(rename = "type")]
    pub device_type: CastingDeviceType,
    pub connected: bool,
    pub state: Option<CastingConnectionState>,
    pub model: Option<String>,
    pub last_seen: Option<String>,
    /// AVTransport control URL from the device description (DLNA playback).
    pub control_url: Option<String>,
    /// RenderingControl control URL from the device description (DLNA volume).
    pub rendering_control_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CastingSession {
    pub device: CastingDevice,
    pub media_url: String,
    pub title: Option<String>,
    pub content_type: Option<String>,
    pub current_time: Option<f64>,
    pub duration: Option<f64>,
    pub volume: Option<f64>,
    pub paused: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackPatch {
    pub current_time: Option<f64>,
    pub volume: Option<f64>,
    pub paused: Option<bool>,
}

static ACTIVE_DEVICE: OnceLock<Mutex<Option<CastingDevice>>> = OnceLock::new();
static ACTIVE_SESSION: OnceLock<Mutex<Option<CastingSession>>> = OnceLock::new();

fn active_device() -> &'static Mutex<Option<CastingDevice>> {
    ACTIVE_DEVICE.get_or_init(|| Mutex::new(None))
}

fn active_session() -> &'static Mutex<Option<CastingSession>> {
    ACTIVE_SESSION.get_or_init(|| Mutex::new(None))
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn device_id(kind: &str, address: &str, port: u16) -> String {
    format!("{kind}:{address}:{port}")
}

fn parse_ssdp_headers(packet: &str) -> HashMap<String, String> {
    packet
        .lines()
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect()
}

fn host_from_location(location: &str) -> Option<(String, u16)> {
    let remainder = location
        .strip_prefix("http://")
        .or_else(|| location.strip_prefix("https://"))?;
    let authority = remainder.split('/').next()?;
    if let Some((host, port)) = authority.rsplit_once(':') {
        Some((
            host.trim_matches(['[', ']']).to_string(),
            port.parse().ok()?,
        ))
    } else {
        Some((
            authority.to_string(),
            if location.starts_with("https://") {
                443
            } else {
                80
            },
        ))
    }
}

fn classify_ssdp(headers: &HashMap<String, String>) -> CastingDeviceType {
    let haystack = format!(
        "{} {} {}",
        headers.get("server").cloned().unwrap_or_default(),
        headers.get("st").cloned().unwrap_or_default(),
        headers.get("usn").cloned().unwrap_or_default()
    )
    .to_ascii_lowercase();

    if haystack.contains("samsung") {
        CastingDeviceType::Smartview
    } else {
        CastingDeviceType::Dlna
    }
}

/// First `<tag>...</tag>` text in an XML document, trimmed. No XML crate is
/// available in the backend, and device descriptions are small and flat.
fn xml_text(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    let text = xml[start..end].trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Control URL of the service whose `<serviceType>` contains `service_type`,
/// scanning `<service>...</service>` blocks in a device description.
fn service_control_url(xml: &str, service_type: &str) -> Option<String> {
    let mut rest = xml;
    while let Some(start) = rest.find("<service>") {
        let block_start = start + "<service>".len();
        let Some(block_end) = rest[block_start..].find("</service>") else {
            break;
        };
        let block = &rest[block_start..block_start + block_end];
        if let Some(found) = xml_text(block, "serviceType") {
            if found.contains(service_type) {
                if let Some(control) = xml_text(block, "controlURL") {
                    return Some(control);
                }
            }
        }
        rest = &rest[block_start + block_end + "</service>".len()..];
    }
    None
}

/// Resolve a (usually relative) control URL against the description LOCATION.
fn resolve_url(base: &str, control: &str) -> String {
    if control.starts_with("http://") || control.starts_with("https://") {
        return control.to_string();
    }
    let Some((scheme, rest)) = base.split_once("://") else {
        return control.to_string();
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    if let Some(path) = control.strip_prefix('/') {
        return format!("{scheme}://{authority}/{path}");
    }
    let base_path = rest.split('/').skip(1).collect::<Vec<_>>().join("/");
    let base_dir = match base_path.rfind('/') {
        Some(index) => &base_path[..index + 1],
        None => "",
    };
    format!("{scheme}://{authority}/{base_dir}{control}")
}

/// Fetch a renderer's device description and return (name, model,
/// av_transport_url, rendering_control_url). Any failure yields None and the
/// caller keeps the SSDP-header fallback values.
fn fetch_description(
    location: &str,
) -> Option<(Option<String>, Option<String>, Option<String>, Option<String>)> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .ok()?;
    let xml = client.get(location).send().ok()?.text().ok()?;
    let name = xml_text(&xml, "friendlyName");
    let manufacturer = xml_text(&xml, "manufacturer");
    let model_name = xml_text(&xml, "modelName");
    let model = match (manufacturer, model_name) {
        (Some(manufacturer), Some(model_name)) => Some(format!("{manufacturer} {model_name}")),
        (None, Some(model_name)) => Some(model_name),
        (Some(manufacturer), None) => Some(manufacturer),
        (None, None) => None,
    };
    let av_transport = service_control_url(&xml, "AVTransport:").map(|url| resolve_url(location, &url));
    let rendering_control =
        service_control_url(&xml, "RenderingControl:").map(|url| resolve_url(location, &url));
    Some((name, model, av_transport, rendering_control))
}

fn discover_ssdp() -> Vec<CastingDevice> {
    let socket = match UdpSocket::bind("0.0.0.0:0") {
        Ok(socket) => socket,
        Err(_) => return Vec::new(),
    };
    let _ = socket.set_read_timeout(Some(Duration::from_millis(450)));
    let request = concat!(
        "M-SEARCH * HTTP/1.1\r\n",
        "HOST: 239.255.255.250:1900\r\n",
        "MAN: \"ssdp:discover\"\r\n",
        "MX: 1\r\n",
        "ST: urn:schemas-upnp-org:device:MediaRenderer:1\r\n\r\n"
    );
    let _ = socket.send_to(request.as_bytes(), "239.255.255.250:1900");

    let started = Instant::now();
    let mut responses: Vec<(HashMap<String, String>, SocketAddr)> = Vec::new();
    while started.elapsed() < Duration::from_millis(1200) {
        let mut buffer = [0_u8; 8192];
        let Ok((size, source)) = socket.recv_from(&mut buffer) else {
            continue;
        };
        let packet = String::from_utf8_lossy(&buffer[..size]);
        responses.push((parse_ssdp_headers(&packet), source));
    }

    // Enrich each response with its device description in parallel; a
    // description fetch that fails keeps the SSDP-header fallback values.
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for (headers, source) in responses {
            handles.push(scope.spawn(move || {
                let location = headers.get("location").cloned().unwrap_or_default();
                let (host, port) = host_from_location(&location)
                    .unwrap_or_else(|| (source.ip().to_string(), source.port()));
                let kind = classify_ssdp(&headers);
                let kind_name = match kind {
                    CastingDeviceType::Smartview => "smartview",
                    _ => "dlna",
                };
                let fallback_name = headers
                    .get("server")
                    .cloned()
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| format!("Media Renderer {}", source.ip()));
                let (name, model, control_url, rendering_control_url) =
                    match fetch_description(&location) {
                        Some((name, model, control_url, rendering_control_url)) => (
                            name.unwrap_or(fallback_name),
                            model.or_else(|| headers.get("server").cloned()),
                            control_url,
                            rendering_control_url,
                        ),
                        None => (
                            fallback_name,
                            headers.get("server").cloned(),
                            None,
                            None,
                        ),
                    };
                let id = device_id(kind_name, &host, port);
                CastingDevice {
                    id,
                    name,
                    address: Some(host),
                    port: Some(port),
                    device_type: kind,
                    connected: false,
                    state: Some(CastingConnectionState::Available),
                    model,
                    last_seen: Some(now_iso()),
                    control_url,
                    rendering_control_url,
                }
            }));
        }
        let mut devices = Vec::new();
        for handle in handles {
            if let Ok(device) = handle.join() {
                devices.push(device);
            }
        }
        devices
    })
}

fn encode_dns_name(name: &str) -> Vec<u8> {
    let mut encoded = Vec::new();
    for label in name.trim_end_matches('.').split('.') {
        encoded.push(label.len() as u8);
        encoded.extend_from_slice(label.as_bytes());
    }
    encoded.push(0);
    encoded
}

/// One decoded mDNS resource record.
#[derive(Debug, Clone)]
enum MdnsRdata {
    Ptr(String),
    Srv { port: u16, target: String },
    Txt(Vec<(String, String)>),
    A(IpAddr),
    Other,
}

#[derive(Debug, Clone)]
struct MdnsAnswer {
    name: String,
    rdata: MdnsRdata,
}

/// Decode one DNS name at `offset`, following compression pointers.
/// Returns the dotted name; `offset` ends just past the name (or past the
/// pointer, when a pointer was followed).
fn decode_dns_name(packet: &[u8], offset: &mut usize) -> Result<String, String> {
    let mut labels: Vec<String> = Vec::new();
    let mut position = *offset;
    let mut jumped = false;
    let mut jumps = 0;
    loop {
        let byte = *packet.get(position).ok_or("DNS name overruns packet")?;
        if byte & 0xc0 == 0xc0 {
            let high = (byte & 0x3f) as usize;
            let low = *packet.get(position + 1).ok_or("DNS pointer overruns packet")? as usize;
            if !jumped {
                *offset = position + 2;
                jumped = true;
            }
            jumps += 1;
            if jumps > 10 {
                return Err("too many DNS compression jumps".to_string());
            }
            position = (high << 8) | low;
            continue;
        }
        if byte == 0 {
            if !jumped {
                *offset = position + 1;
            }
            break;
        }
        let length = byte as usize;
        let start = position + 1;
        let end = start + length;
        if end > packet.len() {
            return Err("DNS label overruns packet".to_string());
        }
        labels.push(String::from_utf8_lossy(&packet[start..end]).to_string());
        position = end;
    }
    Ok(labels.join("."))
}

fn read_u16(packet: &[u8], offset: &mut usize) -> Result<u16, String> {
    let bytes = packet
        .get(*offset..*offset + 2)
        .ok_or("DNS field overruns packet")?;
    *offset += 2;
    Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn read_u32(packet: &[u8], offset: &mut usize) -> Result<u32, String> {
    let bytes = packet
        .get(*offset..*offset + 4)
        .ok_or("DNS field overruns packet")?;
    *offset += 4;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Parse the answer + authority + additional records of one mDNS response.
fn parse_mdns_packet(packet: &[u8]) -> Vec<MdnsAnswer> {
    let mut answers = Vec::new();
    if packet.len() < 12 {
        return answers;
    }
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    let ancount = u16::from_be_bytes([packet[6], packet[7]]) as usize;
    let nscount = u16::from_be_bytes([packet[8], packet[9]]) as usize;
    let arcount = u16::from_be_bytes([packet[10], packet[11]]) as usize;
    let mut offset = 12;
    // Skip the question section.
    for _ in 0..qdcount {
        if decode_dns_name(packet, &mut offset).is_err() {
            return answers;
        }
        if read_u16(packet, &mut offset).is_err() || read_u16(packet, &mut offset).is_err() {
            return answers;
        }
    }
    for _ in 0..(ancount + nscount + arcount) {
        let Ok(name) = decode_dns_name(packet, &mut offset) else {
            break;
        };
        let Ok(rtype) = read_u16(packet, &mut offset) else {
            break;
        };
        if read_u16(packet, &mut offset).is_err() {
            break;
        }
        if read_u32(packet, &mut offset).is_err() {
            break;
        }
        let Ok(rdlength) = read_u16(packet, &mut offset) else {
            break;
        };
        let rdata_start = offset;
        let rdata_end = offset + rdlength as usize;
        if rdata_end > packet.len() {
            break;
        }
        let rdata = match rtype {
            12 => {
                let mut at = rdata_start;
                decode_dns_name(packet, &mut at)
                    .map(MdnsRdata::Ptr)
                    .unwrap_or(MdnsRdata::Other)
            }
            33 => {
                let mut at = rdata_start;
                let parsed = (|| {
                    read_u16(packet, &mut at).ok()?;
                    read_u16(packet, &mut at).ok()?;
                    let port = read_u16(packet, &mut at).ok()?;
                    let target = decode_dns_name(packet, &mut at).ok()?;
                    Some(MdnsRdata::Srv { port, target })
                })();
                parsed.unwrap_or(MdnsRdata::Other)
            }
            16 => {
                let mut entries = Vec::new();
                let mut at = rdata_start;
                while at < rdata_end {
                    let length = packet[at] as usize;
                    at += 1;
                    if at + length > rdata_end {
                        break;
                    }
                    let text = String::from_utf8_lossy(&packet[at..at + length]).to_string();
                    at += length;
                    if let Some((key, value)) = text.split_once('=') {
                        entries.push((key.to_string(), value.to_string()));
                    }
                }
                MdnsRdata::Txt(entries)
            }
            1 => {
                if rdlength == 4 {
                    MdnsRdata::A(IpAddr::from([
                        packet[rdata_start],
                        packet[rdata_start + 1],
                        packet[rdata_start + 2],
                        packet[rdata_start + 3],
                    ]))
                } else {
                    MdnsRdata::Other
                }
            }
            _ => MdnsRdata::Other,
        };
        answers.push(MdnsAnswer { name, rdata });
        offset = rdata_end;
    }
    answers
}

/// Short display name for an mDNS instance: "Living Room" from
/// "Living Room._googlecast._tcp.local" (or the raw instance when the
/// service suffix is absent). Decoded DNS names carry no trailing dot,
/// while the queried service name does, so both are trimmed first.
fn instance_display_name(instance: &str, service: &str) -> String {
    let instance = instance.trim_end_matches('.');
    let service = service.trim_end_matches('.');
    let suffix = format!(".{service}");
    instance
        .strip_suffix(&suffix)
        .unwrap_or(instance)
        .to_string()
}

fn mdns_query(service: &str) -> Vec<CastingDevice> {
    let socket = match UdpSocket::bind("0.0.0.0:0") {
        Ok(socket) => socket,
        Err(_) => return Vec::new(),
    };
    let _ = socket.set_read_timeout(Some(Duration::from_millis(350)));
    let mut query = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    query.extend_from_slice(&encode_dns_name(service));
    query.extend_from_slice(&[0, 12, 0, 1]);
    let _ = socket.send_to(&query, "224.0.0.251:5353");

    let started = Instant::now();
    let mut answers: Vec<MdnsAnswer> = Vec::new();
    let mut sources: Vec<IpAddr> = Vec::new();
    while started.elapsed() < Duration::from_millis(900) {
        let mut buffer = [0_u8; 9000];
        let Ok((size, source)) = socket.recv_from(&mut buffer) else {
            continue;
        };
        answers.extend(parse_mdns_packet(&buffer[..size]));
        sources.push(source.ip());
    }

    let (kind, default_port, label) = if service.contains("googlecast") {
        (CastingDeviceType::Chromecast, 8009, "Chromecast")
    } else {
        (CastingDeviceType::Airplay, 7000, "AirPlay")
    };
    let kind_name = if service.contains("googlecast") {
        "chromecast"
    } else {
        "airplay"
    };

    // Assemble one device per PTR instance: SRV gives the port + target host,
    // TXT fn= gives the friendly name, A gives the target's address.
    let mut instances: HashMap<String, (Option<u16>, Option<String>, Option<String>)> =
        HashMap::new();
    let mut addresses: HashMap<String, IpAddr> = HashMap::new();
    for answer in &answers {
        match &answer.rdata {
            MdnsRdata::Ptr(target) => {
                instances.entry(target.clone()).or_default();
            }
            MdnsRdata::Srv { port, target } => {
                let entry = instances.entry(answer.name.clone()).or_default();
                entry.0 = Some(*port);
                entry.1 = Some(target.clone());
            }
            MdnsRdata::Txt(entries) => {
                let entry = instances.entry(answer.name.clone()).or_default();
                if let Some((_, value)) = entries.iter().find(|(key, _)| key == "fn") {
                    entry.2 = Some(value.clone());
                }
            }
            MdnsRdata::A(address) => {
                addresses.insert(answer.name.clone(), *address);
            }
            MdnsRdata::Other => {}
        }
    }
    let fallback_ip = sources.first().copied();
    let mut devices = Vec::new();
    for (instance, (port, target, friendly_name)) in instances {
        let address = target
            .as_ref()
            .and_then(|host| addresses.get(host).copied())
            .or(fallback_ip)
            .map(|ip| ip.to_string());
        let port = port.unwrap_or(default_port);
        let name = friendly_name
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| instance_display_name(&instance, service));
        let address_for_id = address.clone().unwrap_or_else(|| "unknown".to_string());
        let id = device_id(kind_name, &address_for_id, port);
        devices.push(CastingDevice {
            id,
            name: if name.is_empty() {
                format!("{label} {address_for_id}")
            } else {
                name
            },
            address,
            port: Some(port),
            device_type: kind.clone(),
            connected: false,
            state: Some(CastingConnectionState::Available),
            model: None,
            last_seen: Some(now_iso()),
            control_url: None,
            rendering_control_url: None,
        });
    }
    devices
}

fn reachable(device: &CastingDevice) -> bool {
    let Some(address) = device.address.as_deref() else {
        return false;
    };
    let port = device.port.unwrap_or(match device.device_type {
        CastingDeviceType::Chromecast => 8009,
        CastingDeviceType::Airplay => 7000,
        CastingDeviceType::Smartview | CastingDeviceType::Dlna => 80,
    });
    let Ok(ip) = address.parse::<IpAddr>() else {
        return false;
    };
    TcpStream::connect_timeout(&SocketAddr::new(ip, port), Duration::from_secs(2)).is_ok()
}

/// Escape text for an XML element / attribute value.
fn escape_xml(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn guess_content_type(media_url: &str, content_type: Option<&str>) -> String {
    if let Some(known) = content_type.filter(|value| !value.trim().is_empty()) {
        return known.to_string();
    }
    let lower = media_url.to_ascii_lowercase();
    let path = lower.split(['?', '#']).next().unwrap_or(&lower);
    if path.ends_with(".mp4") || path.ends_with(".m4v") {
        "video/mp4".to_string()
    } else if path.ends_with(".mkv") {
        "video/x-matroska".to_string()
    } else if path.ends_with(".webm") {
        "video/webm".to_string()
    } else if path.ends_with(".avi") {
        "video/x-msvideo".to_string()
    } else if path.ends_with(".mov") {
        "video/quicktime".to_string()
    } else if path.ends_with(".mp3") {
        "audio/mpeg".to_string()
    } else if path.ends_with(".flac") {
        "audio/flac".to_string()
    } else if path.ends_with(".wav") {
        "audio/wav".to_string()
    } else if path.ends_with(".jpg") || path.ends_with(".jpeg") {
        "image/jpeg".to_string()
    } else if path.ends_with(".png") {
        "image/png".to_string()
    } else {
        "video/mp4".to_string()
    }
}

/// DIDL-Lite metadata for one media URL, as required by SetAVTransportURI.
fn didl_lite(title: &str, media_url: &str, content_type: &str) -> String {
    let class = if content_type.starts_with("audio/") {
        "object.item.audioItem.musicTrack"
    } else if content_type.starts_with("image/") {
        "object.item.imageItem.photo"
    } else {
        "object.item.videoItem"
    };
    format!(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\"><item id=\"0\" parentID=\"0\" restricted=\"1\"><dc:title>{}</dc:title><upnp:class>{}</upnp:class><res protocolInfo=\"http-get:*:{}:*\" >{}</res></item></DIDL-Lite>",
        escape_xml(title),
        class,
        content_type,
        escape_xml(media_url),
    )
}

/// SOAP envelope for one AVTransport action.
fn soap_envelope(action: &str, inner_xml: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><u:{action} xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\">{inner_xml}</u:{action}></s:Body></s:Envelope>"
    )
}

/// POST one SOAP action; returns the response body. A SOAP fault surfaces
/// its <faultstring> in the error.
fn soap_post(control_url: &str, action: &str, inner_xml: &str) -> Result<String, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .post(control_url)
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .header(
            "SOAPACTION",
            format!("\"urn:schemas-upnp-org:service:AVTransport:1#{action}\""),
        )
        .body(soap_envelope(action, inner_xml))
        .send()
        .map_err(|e| format!("DLNA {action} request failed: {e}"))?;
    let status = response.status();
    let body = response.text().map_err(|e| e.to_string())?;
    if !status.is_success() {
        let detail = xml_text(&body, "faultstring").unwrap_or_else(|| body.clone());
        return Err(format!("DLNA {action} failed ({status}): {detail}"));
    }
    Ok(body)
}

/// POST one RenderingControl action (volume); its SOAPACTION urn differs.
fn rendering_soap_post(control_url: &str, action: &str, inner_xml: &str) -> Result<String, String> {
    let envelope = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><u:{action} xmlns:u=\"urn:schemas-upnp-org:service:RenderingControl:1\">{inner_xml}</u:{action}></s:Body></s:Envelope>"
    );
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .post(control_url)
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .header(
            "SOAPACTION",
            format!("\"urn:schemas-upnp-org:service:RenderingControl:1#{action}\""),
        )
        .body(envelope)
        .send()
        .map_err(|e| format!("DLNA {action} request failed: {e}"))?;
    let status = response.status();
    let body = response.text().map_err(|e| e.to_string())?;
    if !status.is_success() {
        let detail = xml_text(&body, "faultstring").unwrap_or_else(|| body.clone());
        return Err(format!("DLNA {action} failed ({status}): {detail}"));
    }
    Ok(body)
}

/// Seconds as UPnP REL_TIME ("HH:MM:SS").
fn format_rel_time(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    format!("{:02}:{:02}:{:02}", total / 3600, (total / 60) % 60, total % 60)
}

/// UPnP REL_TIME ("HH:MM:SS") as seconds.
fn parse_rel_time(value: &str) -> Option<f64> {
    let parts: Vec<&str> = value.trim().split(':').collect();
    if parts.len() != 3 {
        return None;
    }
    let hours: f64 = parts[0].parse().ok()?;
    let minutes: f64 = parts[1].parse().ok()?;
    let seconds: f64 = parts[2].parse().ok()?;
    Some(hours * 3600.0 + minutes * 60.0 + seconds)
}

fn start_dlna(session: &CastingSession) -> Result<(), String> {
    let control_url = session.device.control_url.as_deref().ok_or(
        "DLNA playback requires renderer AVTransport metadata from discovery".to_string(),
    )?;
    let content_type = guess_content_type(&session.media_url, session.content_type.as_deref());
    let title = session
        .title
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("CinaVault 3.0");
    let metadata = didl_lite(title, &session.media_url, &content_type);
    soap_post(
        control_url,
        "SetAVTransportURI",
        &format!(
            "<InstanceID>0</InstanceID><CurrentURI>{}</CurrentURI><CurrentURIMetaData>{}</CurrentURIMetaData>",
            escape_xml(&session.media_url),
            escape_xml(&metadata),
        ),
    )?;
    soap_post(
        control_url,
        "Play",
        "<InstanceID>0</InstanceID><Speed>1</Speed>",
    )?;
    Ok(())
}

fn dlna_stop(device: &CastingDevice) {
    if let Some(control_url) = device.control_url.as_deref() {
        let _ = soap_post(control_url, "Stop", "<InstanceID>0</InstanceID>");
    }
}

fn dlna_position(control_url: &str) -> Option<(f64, f64)> {
    let body = soap_post(control_url, "GetPositionInfo", "<InstanceID>0</InstanceID>").ok()?;
    let current = xml_text(&body, "RelTime").and_then(|v| parse_rel_time(&v))?;
    let duration = xml_text(&body, "TrackDuration").and_then(|v| parse_rel_time(&v))?;
    Some((current, duration))
}

#[tauri::command]
pub async fn discover_casting_devices() -> Result<Vec<CastingDevice>, String> {
    tauri::async_runtime::spawn_blocking(|| {
        // SSDP and both mDNS probes run in parallel (was sequential, ~3s).
        let (mut ssdp_devices, googlecast_devices, airplay_devices) =
            std::thread::scope(|scope| {
                let ssdp = scope.spawn(discover_ssdp);
                let googlecast = scope.spawn(|| mdns_query("_googlecast._tcp.local."));
                let airplay = scope.spawn(|| mdns_query("_airplay._tcp.local."));
                (
                    ssdp.join().unwrap_or_default(),
                    googlecast.join().unwrap_or_default(),
                    airplay.join().unwrap_or_default(),
                )
            });
        ssdp_devices.extend(googlecast_devices);
        ssdp_devices.extend(airplay_devices);
        let mut unique = HashMap::new();
        for device in ssdp_devices {
            unique.insert(device.id.clone(), device);
        }
        let mut values: Vec<_> = unique.into_values().collect();
        values.sort_by(|left, right| left.name.cmp(&right.name));
        values
    })
    .await
    .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn connect_casting_device(mut device: CastingDevice) -> Result<CastingDevice, String> {
    let check = device.clone();
    let is_reachable = tauri::async_runtime::spawn_blocking(move || reachable(&check))
        .await
        .map_err(|error| error.to_string())?;
    if !is_reachable {
        device.state = Some(CastingConnectionState::Error);
        return Err(format!(
            "{} is not reachable on the local network",
            device.name
        ));
    }
    device.connected = true;
    device.state = Some(CastingConnectionState::Connected);
    device.last_seen = Some(now_iso());
    *active_device().lock().map_err(|error| error.to_string())? = Some(device.clone());
    Ok(device)
}

#[tauri::command]
pub async fn disconnect_casting_device(device: CastingDevice) -> Result<CastingDevice, String> {
    // Best-effort stop on the active session's device before clearing state.
    let session_device = active_session()
        .lock()
        .map_err(|error| error.to_string())?
        .as_ref()
        .map(|session| session.device.clone());
    if let Some(active) = session_device {
        match active.device_type {
            CastingDeviceType::Smartview | CastingDeviceType::Dlna => {
                let stop_device = active.clone();
                let _ = tauri::async_runtime::spawn_blocking(move || dlna_stop(&stop_device)).await;
            }
            CastingDeviceType::Chromecast => {
                if let Some(address) = active.address.as_deref() {
                    if let Ok(ip) = address.parse::<IpAddr>() {
                        let _ = tauri::async_runtime::spawn_blocking(move || {
                            let _ = castv2::stop(ip);
                        })
                        .await;
                    }
                }
            }
            CastingDeviceType::Airplay => {}
        }
    }
    let mut disconnected = device;
    disconnected.connected = false;
    disconnected.state = Some(CastingConnectionState::Available);
    *active_device().lock().map_err(|error| error.to_string())? = None;
    *active_session().lock().map_err(|error| error.to_string())? = None;
    Ok(disconnected)
}

async fn start_airplay(session: &CastingSession) -> Result<(), String> {
    let host = session
        .device
        .address
        .as_deref()
        .ok_or("AirPlay device has no address")?;
    let port = session.device.port.unwrap_or(7000);
    let endpoint = format!("http://{host}:{port}/play");
    let body = format!(
        "Content-Location: {}\nStart-Position: {}\n",
        session.media_url,
        session.current_time.unwrap_or(0.0)
    );
    reqwest::Client::new()
        .post(endpoint)
        .header("Content-Type", "text/parameters")
        .body(body)
        .send()
        .await
        .map_err(|error| error.to_string())?
        .error_for_status()
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn start_casting(session: CastingSession) -> Result<String, String> {
    if session.media_url.trim().is_empty() {
        return Err("Select a reachable media URL before starting playback".to_string());
    }
    let started = match session.device.device_type {
        CastingDeviceType::Airplay => {
            start_airplay(&session).await?;
            format!("Casting started on {}", session.device.name)
        }
        CastingDeviceType::Chromecast => {
            let ip = session
                .device
                .address
                .as_deref()
                .ok_or("Chromecast device has no address")?
                .parse::<IpAddr>()
                .map_err(|_| "Chromecast device address is not an IP address".to_string())?;
            let title = session
                .title
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or("CinaVault 3.0")
                .to_string();
            let content_type =
                guess_content_type(&session.media_url, session.content_type.as_deref());
            let start_time = session.current_time.unwrap_or(0.0);
            let session_for_spawn = session.clone();
            tauri::async_runtime::spawn_blocking(move || {
                castv2::load_media(
                    ip,
                    &session_for_spawn.media_url,
                    &title,
                    &content_type,
                    None,
                    start_time,
                )
            })
            .await
            .map_err(|error| error.to_string())??
        }
        CastingDeviceType::Smartview | CastingDeviceType::Dlna => {
            let session_for_spawn = session.clone();
            tauri::async_runtime::spawn_blocking(move || start_dlna(&session_for_spawn))
                .await
                .map_err(|error| error.to_string())??;
            format!("Casting started on {}", session.device.name)
        }
    };
    *active_session().lock().map_err(|error| error.to_string())? = Some(session.clone());
    Ok(started)
}

#[tauri::command]
pub async fn update_casting_playback(patch: PlaybackPatch) -> Result<CastingSession, String> {
    let mut guard = active_session().lock().map_err(|error| error.to_string())?;
    let session = guard.as_mut().ok_or("No active casting session")?;
    if let Some(value) = patch.current_time {
        session.current_time = Some(value.max(0.0));
    }
    if let Some(value) = patch.volume {
        session.volume = Some(value.clamp(0.0, 1.0));
    }
    if let Some(value) = patch.paused {
        session.paused = Some(value);
    }
    let updated = session.clone();
    drop(guard);

    // Drive the change on the device; a device failure is reported instead of
    // returning a session state the device does not have.
    match updated.device.device_type {
        CastingDeviceType::Smartview | CastingDeviceType::Dlna => {
            if let Some(control_url) = updated.device.control_url.clone() {
                let device_patch = patch.clone();
                let control_url_for_spawn = control_url.clone();
                let rendering_url = updated.device.rendering_control_url.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    if let Some(paused) = device_patch.paused {
                        let action = if paused { "Pause" } else { "Play" };
                        let body = if paused {
                            "<InstanceID>0</InstanceID>".to_string()
                        } else {
                            "<InstanceID>0</InstanceID><Speed>1</Speed>".to_string()
                        };
                        soap_post(&control_url_for_spawn, action, &body)?;
                    }
                    if let Some(current_time) = device_patch.current_time {
                        soap_post(
                            &control_url_for_spawn,
                            "Seek",
                            &format!(
                                "<InstanceID>0</InstanceID><Unit>REL_TIME</Unit><Target>{}</Target>",
                                format_rel_time(current_time)
                            ),
                        )?;
                    }
                    if let Some(volume) = device_patch.volume {
                        if let Some(rendering_url) = rendering_url.as_deref() {
                            let level = (volume.clamp(0.0, 1.0) * 100.0).round() as u32;
                            rendering_soap_post(
                                rendering_url,
                                "SetVolume",
                                &format!(
                                    "<InstanceID>0</InstanceID><Channel>Master</Channel><DesiredVolume>{level}</DesiredVolume>"
                                ),
                            )?;
                        }
                    }
                    Ok::<(), String>(())
                })
                .await
                .map_err(|error| error.to_string())??;
                // Best-effort position refresh after a device change.
                if let Ok(Some((current, duration))) =
                    tauri::async_runtime::spawn_blocking(move || dlna_position(&control_url)).await
                {
                    let mut guard = active_session().lock().map_err(|error| error.to_string())?;
                    if let Some(session) = guard.as_mut() {
                        session.current_time = Some(current);
                        session.duration = Some(duration);
                        return Ok(session.clone());
                    }
                }
            }
        }
        CastingDeviceType::Chromecast => {
            if let Some(address) = updated.device.address.as_deref() {
                let ip = address
                    .parse::<IpAddr>()
                    .map_err(|_| "Chromecast device address is not an IP address".to_string())?;
                let device_patch = patch.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    if let Some(paused) = device_patch.paused {
                        castv2::set_playing(ip, paused)?;
                    }
                    if let Some(current_time) = device_patch.current_time {
                        castv2::seek(ip, current_time)?;
                    }
                    if let Some(volume) = device_patch.volume {
                        castv2::set_volume(ip, volume)?;
                    }
                    Ok::<(), String>(())
                })
                .await
                .map_err(|error| error.to_string())??;
            }
        }
        CastingDeviceType::Airplay => {}
    }
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_text_finds_first_tag() {
        let xml = "<root><friendlyName>Living Room TV</friendlyName><modelName>X1</modelName></root>";
        assert_eq!(xml_text(xml, "friendlyName").as_deref(), Some("Living Room TV"));
        assert_eq!(xml_text(xml, "missing"), None);
    }

    #[test]
    fn service_control_url_picks_the_right_service() {
        let xml = "<device><serviceList>\
            <service><serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType><controlURL>/ctl/RC</controlURL></service>\
            <service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType><controlURL>/ctl/AVT</controlURL></service>\
            </serviceList></device>";
        assert_eq!(
            service_control_url(xml, "AVTransport:").as_deref(),
            Some("/ctl/AVT")
        );
        assert_eq!(
            service_control_url(xml, "RenderingControl:").as_deref(),
            Some("/ctl/RC")
        );
        assert_eq!(service_control_url(xml, "ContentDirectory:"), None);
    }

    #[test]
    fn resolve_url_handles_absolute_root_relative_and_relative() {
        assert_eq!(
            resolve_url("http://192.168.1.10:1400/dev/desc.xml", "http://other:8080/ctl"),
            "http://other:8080/ctl"
        );
        assert_eq!(
            resolve_url("http://192.168.1.10:1400/dev/desc.xml", "/ctl/AVT"),
            "http://192.168.1.10:1400/ctl/AVT"
        );
        assert_eq!(
            resolve_url("http://192.168.1.10:1400/dev/desc.xml", "ctl/AVT"),
            "http://192.168.1.10:1400/dev/ctl/AVT"
        );
    }

    #[test]
    fn escape_xml_escapes_all_five() {
        assert_eq!(
            escape_xml("A & B <C> \"D\" 'E'"),
            "A &amp; B &lt;C&gt; &quot;D&quot; &apos;E&apos;"
        );
    }

    #[test]
    fn didl_lite_uses_video_class_and_escapes() {
        let didl = didl_lite("Tom & Jerry", "http://host/a b.mp4", "video/mp4");
        assert!(didl.contains("<dc:title>Tom &amp; Jerry</dc:title>"));
        assert!(didl.contains("<upnp:class>object.item.videoItem</upnp:class>"));
        assert!(didl.contains("http-get:*:video/mp4:*"));
        assert!(didl.contains("http://host/a b.mp4"));
        let audio = didl_lite("Song", "http://host/s.mp3", "audio/mpeg");
        assert!(audio.contains("object.item.audioItem.musicTrack"));
    }

    #[test]
    fn soap_envelope_wraps_action_with_avtransport_urn() {
        let envelope = soap_envelope("Play", "<InstanceID>0</InstanceID><Speed>1</Speed>");
        assert!(envelope.contains("<u:Play xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\">"));
        assert!(envelope.contains("<InstanceID>0</InstanceID>"));
        assert!(envelope.contains("</u:Play>"));
    }

    #[test]
    fn rel_time_round_trips() {
        assert_eq!(format_rel_time(0.0), "00:00:00");
        assert_eq!(format_rel_time(3661.4), "01:01:01");
        assert_eq!(format_rel_time(359_999.0), "99:59:59");
        assert_eq!(parse_rel_time("01:01:01").unwrap(), 3661.0);
        assert_eq!(parse_rel_time("not-a-time"), None);
    }

    #[test]
    fn guess_content_type_by_extension() {
        assert_eq!(guess_content_type("http://h/f.mkv", None), "video/x-matroska");
        assert_eq!(guess_content_type("http://h/f.mp3", None), "audio/mpeg");
        assert_eq!(
            guess_content_type("http://h/f.mp4", Some("video/webm")),
            "video/webm"
        );
    }

    #[test]
    fn instance_display_name_strips_service_suffix() {
        assert_eq!(
            instance_display_name("Living Room._googlecast._tcp.local.", "_googlecast._tcp.local."),
            "Living Room"
        );
        assert_eq!(
            instance_display_name("Speaker._airplay._tcp.local.", "_airplay._tcp.local."),
            "Speaker"
        );
    }

    #[test]
    fn mdns_packet_parses_ptr_srv_txt_and_a() {
        // Hand-built response: one question (_googlecast PTR) + PTR + SRV +
        // TXT + A answers, with a compression pointer in the PTR name.
        let mut packet: Vec<u8> = vec![0, 0, 0x84, 0, 0, 1, 0, 4, 0, 0, 0, 0];
        // Question: _googlecast._tcp.local. PTR IN
        packet.extend_from_slice(&encode_dns_name("_googlecast._tcp.local."));
        packet.extend_from_slice(&[0, 12, 0, 1]);
        // Answer 1: PTR _googlecast._tcp.local. -> Living Room._googlecast._tcp.local.
        // Name = pointer to offset 12 (0xc00c).
        packet.extend_from_slice(&[0xc0, 0x0c, 0, 12, 0, 1, 0, 0, 0, 120]);
        let ptr_len_pos = packet.len();
        packet.extend_from_slice(&[0, 0]); // rdlength
        let ptr_rdata_start = packet.len();
        packet.extend_from_slice(&encode_dns_name("Living Room._googlecast._tcp.local."));
        let ptr_rdata_len = packet.len() - ptr_rdata_start;
        packet[ptr_len_pos] = (ptr_rdata_len >> 8) as u8;
        packet[ptr_len_pos + 1] = (ptr_rdata_len & 0xff) as u8;
        // Answer 2: SRV Living Room._googlecast._tcp.local. -> port 8009, target Chromecast-abc.local.
        packet.extend_from_slice(&encode_dns_name("Living Room._googlecast._tcp.local."));
        packet.extend_from_slice(&[0, 33, 0, 1, 0, 0, 0, 120]);
        let srv_len_pos = packet.len();
        packet.extend_from_slice(&[0, 0]);
        let srv_rdata_start = packet.len();
        packet.extend_from_slice(&[0, 0, 0, 0, 0x1f, 0x49]); // priority, weight, port 8009
        packet.extend_from_slice(&encode_dns_name("Chromecast-abc.local."));
        let srv_rdata_len = packet.len() - srv_rdata_start;
        packet[srv_len_pos] = (srv_rdata_len >> 8) as u8;
        packet[srv_len_pos + 1] = (srv_rdata_len & 0xff) as u8;
        // Answer 3: TXT Living Room._googlecast._tcp.local. fn=Living Room
        packet.extend_from_slice(&encode_dns_name("Living Room._googlecast._tcp.local."));
        packet.extend_from_slice(&[0, 16, 0, 1, 0, 0, 0, 120]);
        let txt_len_pos = packet.len();
        packet.extend_from_slice(&[0, 0]);
        let txt_rdata_start = packet.len();
        packet.push(14);
        packet.extend_from_slice(b"fn=Living Room");
        let txt_rdata_len = packet.len() - txt_rdata_start;
        packet[txt_len_pos] = (txt_rdata_len >> 8) as u8;
        packet[txt_len_pos + 1] = (txt_rdata_len & 0xff) as u8;
        // Answer 4: A Chromecast-abc.local. -> 192.168.1.42
        packet.extend_from_slice(&encode_dns_name("Chromecast-abc.local."));
        packet.extend_from_slice(&[0, 1, 0, 1, 0, 0, 0, 120, 0, 4, 192, 168, 1, 42]);

        let answers = parse_mdns_packet(&packet);
        assert_eq!(answers.len(), 4);
        assert!(matches!(&answers[0].rdata, MdnsRdata::Ptr(name) if name == "Living Room._googlecast._tcp.local"));
        assert!(matches!(&answers[1].rdata, MdnsRdata::Srv { port: 8009, .. }));
        assert!(matches!(&answers[2].rdata, MdnsRdata::Txt(entries) if entries.iter().any(|(k, v)| k == "fn" && v == "Living Room")));
        assert!(matches!(&answers[3].rdata, MdnsRdata::A(ip) if ip.to_string() == "192.168.1.42"));
    }
}
