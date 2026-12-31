//! `UPnP` IGD discovery and UDP port mapping over gateway-local HTTP and SOAP.

use std::{
	borrow::Cow,
	net::{Ipv4Addr, SocketAddrV4},
	time::Duration,
};

use stencil_xml::{Document, Node, ParsingOptions};
use tokio::{
	io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
	net::{TcpStream, UdpSocket},
	time::{Instant, timeout, timeout_at},
};
use url::{Host, Position, Url};

use super::{
	LIFETIME, LeasePolicy, Mapping, PortmapError, Protocol, external_ipv4, protocol_error,
};

/// Protocol name used in display and errors.
pub(super) const NAME: &str = "UPnP";
const SSDP: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900);
const HTTP_TIMEOUT: Duration = Duration::from_secs(3);
const HEADER_LIMIT: usize = 32 * 1024;
const DEVICE_LIMIT: usize = 1024 * 1024;
const SOAP_LIMIT: usize = 256 * 1024;

struct Endpoint {
	url:     Url,
	address: SocketAddrV4,
}

impl Endpoint {
	fn parse(value: &str, gateway: Ipv4Addr) -> Result<Self, PortmapError> {
		let url = Url::parse(value).map_err(|_| PortmapError::InvalidUrl(value.into()))?;
		Self::new(url, gateway)
	}

	fn new(url: Url, gateway: Ipv4Addr) -> Result<Self, PortmapError> {
		if url.scheme() != "http"
			|| url.host() != Some(Host::Ipv4(gateway))
			|| !url.username().is_empty()
			|| url.password().is_some()
		{
			return Err(PortmapError::InvalidUrl(url.into()));
		}
		let address = SocketAddrV4::new(gateway, url.port().unwrap_or(80));
		Ok(Self { url, address })
	}

	fn target(&self) -> &str {
		&self.url[Position::BeforePath..Position::AfterQuery]
	}
}

/// SOAP endpoint and ports needed to renew or remove a `UPnP` UDP mapping.
pub(super) struct Lease {
	control: Endpoint,
	service: String,
	lan:     Ipv4Addr,
	port:    u16,
	policy:  LeasePolicy,
}

impl Lease {
	/// Adds or renews this lease, retrying with a permanent lease only when
	/// `policy` allows it.
	pub(super) async fn add(&self) -> Result<Duration, PortmapError> {
		match self.add_for(LIFETIME).await {
			Err(PortmapError::SoapFault { code: 725, .. })
				if self.policy == LeasePolicy::AllowPermanent =>
			{
				self.add_for(0).await?;
				Ok(Duration::ZERO)
			},
			result => {
				result?;
				Ok(Duration::from_secs(u64::from(LIFETIME)))
			},
		}
	}

	async fn add_for(&self, lifetime: u32) -> Result<(), PortmapError> {
		let Self { port, lan, .. } = self;
		let arguments = format!(
			"<NewRemoteHost></NewRemoteHost><NewExternalPort>{port}</\
			 NewExternalPort><NewProtocol>UDP</NewProtocol><NewInternalPort>{port}</\
			 NewInternalPort><NewInternalClient>{lan}</NewInternalClient><NewEnabled>1</\
			 NewEnabled><NewPortMappingDescription>stencil</\
			 NewPortMappingDescription><NewLeaseDuration>{lifetime}</NewLeaseDuration>"
		);
		soap(self, "AddPortMapping", &arguments, |_| Ok(())).await?;
		Ok(())
	}

	/// Deletes only this lease's external UDP port with an empty remote-host
	/// filter.
	pub(super) async fn delete(&self) -> Result<(), PortmapError> {
		let arguments = format!(
			"<NewRemoteHost></NewRemoteHost><NewExternalPort>{}</NewExternalPort><NewProtocol>UDP</\
			 NewProtocol>",
			self.port
		);
		soap(self, "DeletePortMapping", &arguments, |_| Ok(())).await?;
		Ok(())
	}
}

/// Discovers the gateway's IGD service and maps one UDP port.
pub(super) async fn map(
	gateway: Ipv4Addr,
	lan: Ipv4Addr,
	port: u16,
	policy: LeasePolicy,
) -> Result<Mapping, PortmapError> {
	let location = discover(gateway, lan).await?;
	map_at(&location, gateway, lan, port, policy).await
}

async fn map_at(
	location: &Endpoint,
	gateway: Ipv4Addr,
	lan: Ipv4Addr,
	port: u16,
	policy: LeasePolicy,
) -> Result<Mapping, PortmapError> {
	let reply = get(location).await?;
	if reply.status != 200 {
		return Err(PortmapError::Http {
			status: reply.status,
			detail: "fetching device description".into(),
		});
	}
	let xml = xml_string(reply.body)?;
	let lease = wan_service(&xml, location, gateway, lan, port, policy)?;
	let ip = soap(&lease, "GetExternalIPAddress", "", |root| {
		let address = text(root, "NewExternalIPAddress")
			.ok_or_else(|| protocol_error(NAME, "response has no external IPv4 address"))?;
		address
			.parse()
			.map_err(|_| protocol_error(NAME, format!("invalid external IPv4 address {address:?}")))
	})
	.await?;
	let external = SocketAddrV4::new(external_ipv4(NAME, ip)?, port);
	let mut mapping = Mapping {
		protocol: Protocol::Upnp,
		external,
		lifetime: Duration::ZERO,
		lease: Some(super::Lease::Upnp(lease)),
	};
	if let Err(error) = mapping.renew().await {
		if matches!(error, PortmapError::SoapFault { .. }) {
			mapping.lease = None;
		} else {
			let _ = mapping.delete().await;
		}
		return Err(error);
	}
	Ok(mapping)
}

async fn discover(gateway: Ipv4Addr, lan: Ipv4Addr) -> Result<Endpoint, PortmapError> {
	let socket = UdpSocket::bind(SocketAddrV4::new(lan, 0)).await?;
	let deadline = Instant::now() + Duration::from_millis(2500);
	for version in [1, 2] {
		let search = format!(
			"M-SEARCH * HTTP/1.1\r\nHOST: {SSDP}\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: \
			 urn:schemas-upnp-org:device:InternetGatewayDevice:{version}\r\n\r\n"
		);
		timeout_at(deadline, socket.send_to(search.as_bytes(), SSDP))
			.await
			.map_err(|_| PortmapError::Timeout)??;
	}
	let mut bytes = [0; 8192];
	while Instant::now() < deadline {
		let (n, from) = timeout_at(deadline, socket.recv_from(&mut bytes))
			.await
			.map_err(|_| PortmapError::Timeout)??;
		if from.ip() != gateway {
			continue;
		}
		let response = String::from_utf8_lossy(&bytes[..n]);
		let mut lines = response.lines();
		if lines.next().and_then(|line| parse_status(line.as_bytes())) != Some(200) {
			continue;
		}
		for line in lines {
			if let Some((key, value)) = line.split_once(':')
				&& key.eq_ignore_ascii_case("location")
			{
				return Endpoint::parse(value.trim(), gateway);
			}
		}
	}
	Err(PortmapError::Timeout)
}

fn wan_service(
	xml: &str,
	location: &Endpoint,
	gateway: Ipv4Addr,
	lan: Ipv4Addr,
	port: u16,
	policy: LeasePolicy,
) -> Result<Lease, PortmapError> {
	let doc = parse_xml(xml)?;
	let root = doc.root_element();
	for service in elements(root, "service") {
		let Some(kind) = text(service, "serviceType") else {
			continue;
		};
		if matches!(
			kind.as_ref(),
			"urn:schemas-upnp-org:service:WANIPConnection:1"
				| "urn:schemas-upnp-org:service:WANIPConnection:2"
				| "urn:schemas-upnp-org:service:WANPPPConnection:1"
		) {
			let control = text(service, "controlURL")
				.ok_or_else(|| protocol_error(NAME, "WAN service has no controlURL"))?;
			let base = text(root, "URLBase");
			let control = resolve(location, base.as_deref(), &control, gateway)?;
			return Ok(Lease { control, service: kind.into_owned(), lan, port, policy });
		}
	}
	Err(protocol_error(
		NAME,
		"device description has no WANIPConnection or WANPPPConnection service",
	))
}

fn resolve(
	location: &Endpoint,
	base: Option<&str>,
	control: &str,
	gateway: Ipv4Addr,
) -> Result<Endpoint, PortmapError> {
	if control.is_empty() {
		return Err(PortmapError::InvalidUrl("empty controlURL".into()));
	}
	let base = match base.filter(|value| !value.is_empty()) {
		Some(base) => Endpoint::parse(base, gateway)?.url,
		None => location
			.url
			.join("/")
			.map_err(|_| PortmapError::InvalidUrl(location.url.to_string()))?,
	};
	let url = base
		.join(control)
		.map_err(|_| PortmapError::InvalidUrl(control.into()))?;
	Endpoint::new(url, gateway)
}

async fn soap<T>(
	lease: &Lease,
	action: &str,
	arguments: &str,
	read: impl FnOnce(Node<'_, '_>) -> Result<T, PortmapError>,
) -> Result<T, PortmapError> {
	let body = format!(
		"<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
		 s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
		 <u:{action} xmlns:u=\"{}\">{arguments}</u:{action}></s:Body></s:Envelope>",
		lease.service
	);
	let reply = post(&lease.control, &lease.service, action, &body).await?;
	let xml = xml_string(reply.body)?;
	let doc = match parse_xml(&xml) {
		Ok(doc) => doc,
		Err(_) if !(200..300).contains(&reply.status) => {
			return Err(PortmapError::Http { status: reply.status, detail: action.into() });
		},
		Err(error) => return Err(error),
	};
	let root = doc.root_element();
	soap_reply(action, reply.status, root)?;
	read(root)
}

fn xml_string(bytes: Vec<u8>) -> Result<String, PortmapError> {
	String::from_utf8(bytes).map_err(|_| protocol_error(NAME, "invalid UTF-8 XML reply"))
}

fn parse_xml(xml: &str) -> Result<Document<'_>, PortmapError> {
	// Some gateways omit namespace bindings. We select by local name and
	// already limit HTTP bodies; leave DTD entities disabled.
	let options = ParsingOptions { allow_unbound_prefixes: true, ..ParsingOptions::default() };
	Document::parse_with_options(xml, options)
		.map_err(|error| protocol_error(NAME, format!("invalid XML reply: {error}")))
}

fn soap_reply(action: &str, status: u16, root: Node<'_, '_>) -> Result<(), PortmapError> {
	if let Some(code) = text(root, "errorCode") {
		let code = code
			.parse()
			.map_err(|_| protocol_error(NAME, "invalid SOAP fault code"))?;
		let description = text(root, "errorDescription")
			.map_or_else(|| "unspecified SOAP fault".into(), Cow::into_owned);
		return Err(PortmapError::SoapFault { code, description });
	}
	if !(200..300).contains(&status) {
		let detail = text(root, "faultstring").map_or_else(|| action.into(), Cow::into_owned);
		return Err(PortmapError::Http { status, detail });
	}
	let expected = format!("{action}Response");
	if elements(root, &expected).next().is_none() {
		return Err(protocol_error(NAME, format!("reply has no {expected}")));
	}
	Ok(())
}

fn elements<'a, 'input>(
	root: Node<'a, 'input>,
	name: &str,
) -> impl Iterator<Item = Node<'a, 'input>> {
	root
		.descendants()
		.filter(move |node| node.has_tag_name(name))
}

fn text<'a>(root: Node<'a, '_>, name: &str) -> Option<Cow<'a, str>> {
	Some(match elements(root, name).next()?.child_text() {
		Cow::Borrowed(text) => Cow::Borrowed(text.trim()),
		Cow::Owned(mut text) => {
			text.truncate(text.trim_end().len());
			let leading = text.len() - text.trim_start().len();
			drop(text.drain(..leading));
			Cow::Owned(text)
		},
	})
}

struct Response {
	status: u16,
	body:   Vec<u8>,
}

async fn get(endpoint: &Endpoint) -> Result<Response, PortmapError> {
	let headers = format!(
		"GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
		endpoint.target(),
		endpoint.address
	);
	request(endpoint, &headers, "", DEVICE_LIMIT).await
}

async fn post(
	endpoint: &Endpoint,
	service: &str,
	action: &str,
	body: &str,
) -> Result<Response, PortmapError> {
	let headers = format!(
		"POST {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Type: {}; \
		 charset=\"utf-8\"\r\nSOAPAction: \"{service}#{action}\"\r\nContent-Length: {}\r\n\r\n",
		endpoint.target(),
		endpoint.address,
		stencil_filetype::mime::TEXT_XML,
		body.len()
	);
	request(endpoint, &headers, body, SOAP_LIMIT).await
}

async fn request(
	endpoint: &Endpoint,
	headers: &str,
	body: &str,
	limit: usize,
) -> Result<Response, PortmapError> {
	timeout(HTTP_TIMEOUT, async {
		// Use the checked numeric address directly: no DNS or redirects.
		let mut stream = TcpStream::connect(endpoint.address).await?;
		stream.write_all(headers.as_bytes()).await?;
		stream.write_all(body.as_bytes()).await?;
		read_response(&mut BufReader::new(stream), limit).await
	})
	.await
	.map_err(|_| PortmapError::Timeout)?
}

async fn read_response(
	reader: &mut (impl AsyncBufRead + Unpin),
	limit: usize,
) -> Result<Response, PortmapError> {
	let mut buf = Vec::new();
	let mut head_budget = HEADER_LIMIT;
	let (status, length, chunked) = loop {
		let line = read_line(reader, &mut buf, &mut head_budget).await?;
		let status =
			parse_status(line).ok_or_else(|| protocol_error(NAME, "invalid HTTP status line"))?;
		let mut length = None;
		let mut chunked = false;
		loop {
			let line = read_line(reader, &mut buf, &mut head_budget).await?;
			if line.is_empty() {
				break;
			}
			let colon = line
				.iter()
				.position(|&byte| byte == b':')
				.ok_or_else(|| protocol_error(NAME, "invalid HTTP header"))?;
			let name = &line[..colon];
			let value = line[colon + 1..].trim_ascii();
			if name.eq_ignore_ascii_case(b"content-length") {
				let count = std::str::from_utf8(value)
					.ok()
					.and_then(|value| value.parse::<usize>().ok())
					.ok_or_else(|| protocol_error(NAME, "invalid HTTP Content-Length"))?;
				if length
					.replace(count)
					.is_some_and(|previous| previous != count)
				{
					return Err(protocol_error(NAME, "conflicting HTTP Content-Length values"));
				}
			} else if name.eq_ignore_ascii_case(b"transfer-encoding") {
				if chunked || !value.eq_ignore_ascii_case(b"chunked") {
					return Err(protocol_error(NAME, "unsupported HTTP Transfer-Encoding"));
				}
				chunked = true;
			}
		}
		if status == 101 {
			return Err(protocol_error(NAME, "unexpected HTTP protocol switch"));
		}
		if status >= 200 {
			break (status, length, chunked);
		}
	};
	let body = if matches!(status, 204 | 304) {
		Vec::new()
	} else if chunked {
		read_chunks(reader, &mut buf, limit).await?
	} else if let Some(length) = length {
		if length > limit {
			return Err(body_too_large());
		}
		let mut body = vec![0; length];
		reader.read_exact(&mut body).await?;
		body
	} else {
		let mut body = Vec::new();
		reader
			.take((limit + 1) as u64)
			.read_to_end(&mut body)
			.await?;
		if body.len() > limit {
			return Err(body_too_large());
		}
		body
	};
	Ok(Response { status, body })
}

fn parse_status(line: &[u8]) -> Option<u16> {
	let mut fields = line.splitn(3, |&byte| byte == b' ');
	if !matches!(fields.next()?, b"HTTP/1.0" | b"HTTP/1.1") {
		return None;
	}
	let code = fields.next()?;
	if code.len() != 3 || !code.iter().all(u8::is_ascii_digit) {
		return None;
	}
	let status = std::str::from_utf8(code).ok()?.parse().ok()?;
	(100..600).contains(&status).then_some(status)
}

async fn read_line<'a>(
	reader: &mut (impl AsyncBufRead + Unpin),
	buf: &'a mut Vec<u8>,
	remaining: &mut usize,
) -> Result<&'a [u8], PortmapError> {
	buf.clear();
	let count = reader
		.take(*remaining as u64)
		.read_until(b'\n', buf)
		.await?;
	*remaining -= count;
	buf.strip_suffix(b"\r\n")
		.ok_or_else(|| protocol_error(NAME, "truncated or oversized HTTP line"))
}

async fn read_chunks(
	reader: &mut (impl AsyncBufRead + Unpin),
	buf: &mut Vec<u8>,
	limit: usize,
) -> Result<Vec<u8>, PortmapError> {
	let mut body = Vec::new();
	loop {
		let mut budget = HEADER_LIMIT;
		let line = read_line(reader, buf, &mut budget).await?;
		let digits = line
			.split(|&byte| byte == b';')
			.next()
			.unwrap_or_default()
			.trim_ascii();
		if digits.is_empty() || !digits.iter().all(u8::is_ascii_hexdigit) {
			return Err(protocol_error(NAME, "invalid HTTP chunk size"));
		}
		let size = std::str::from_utf8(digits)
			.ok()
			.and_then(|digits| usize::from_str_radix(digits, 16).ok())
			.ok_or_else(body_too_large)?;
		if size == 0 {
			while !read_line(reader, buf, &mut budget).await?.is_empty() {}
			return Ok(body);
		}
		let at = body.len();
		if size > limit - at {
			return Err(body_too_large());
		}
		body.resize(at + size, 0);
		reader.read_exact(&mut body[at..]).await?;
		let mut end = [0; 2];
		reader.read_exact(&mut end).await?;
		if end != *b"\r\n" {
			return Err(protocol_error(NAME, "missing HTTP chunk terminator"));
		}
	}
}

fn body_too_large() -> PortmapError {
	protocol_error(NAME, "HTTP reply exceeds the body limit")
}

#[cfg(test)]
mod tests {
	use super::*;

	const GATEWAY: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 1);

	#[test]
	fn xml_extracts_named_elements_and_unescapes_text_once() {
		let xml = "<?xml version=\"1.0\"?><device xmlns:other=\"urn:other\" \
		           xmlns:a=\"urn:a\"><!--<service>fake</service>--><other:serviceName>not a \
		           service</other:serviceName><a:service x=\"y\"><a:controlURL> \
		           /ctl?x=1&amp;y=&amp;lt; </a:controlURL></a:service><service /></device>";
		let doc = parse_xml(xml).unwrap();
		let mut services = elements(doc.root_element(), "service");
		assert_eq!(text(services.next().unwrap(), "controlURL").as_deref(), Some("/ctl?x=1&y=&lt;"));
		assert!(services.next().unwrap().text().is_none());
		assert_eq!(services.next(), None);
	}

	#[test]
	fn soap_fault_keeps_the_gateway_code_and_description() {
		let xml = "<s:Fault><detail><u:UPnPError><errorCode>725</\
		           errorCode><errorDescription>Permanent &amp; \
		           enabled</errorDescription></u:UPnPError></detail></s:Fault>";
		let reply = |status, xml| {
			let doc = parse_xml(xml)?;
			soap_reply("AddPortMapping", status, doc.root_element())
		};
		assert!(matches!(reply(500, xml), Err(PortmapError::SoapFault {
			code: 725, description
		}) if description == "Permanent & enabled"));
		assert!(reply(200, "<u:AddPortMappingResponse xmlns:u=\"urn:upnp\" />").is_ok());
		assert!(reply(200, "<u:AddPortMappingResponse />").is_ok());
		let entity = "<!DOCTYPE r [<!ENTITY x \
		              'expanded'>]><u:AddPortMappingResponse>&x;</u:AddPortMappingResponse>";
		assert!(reply(200, entity).is_err());
		assert!(matches!(reply(500, "<faultstring>refused</faultstring>"),
			Err(PortmapError::Http { status: 500, detail }) if detail == "refused"));
	}

	#[tokio::test]
	async fn reads_chunked_http_extensions_and_trailers() {
		let bytes = &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: Chunked\r\n\r\n4;foo=bar\r\nWiki\r\n5\r\npedia\r\n0\r\nExtra: trailer\r\n\r\n"[..];
		let reply = read_response(&mut BufReader::new(bytes), 9).await.unwrap();
		assert_eq!(reply.status, 200);
		assert_eq!(reply.body, b"Wikipedia");
		assert!(matches!(read_response(&mut BufReader::new(bytes), 8).await,
			Err(PortmapError::Protocol { detail, .. }) if detail.contains("body limit")));
	}

	#[tokio::test]
	async fn bounds_fixed_length_and_eof_http_bodies() {
		let fixed = &b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabcignored"[..];
		assert_eq!(
			read_response(&mut BufReader::new(fixed), 3)
				.await
				.unwrap()
				.body,
			b"abc"
		);
		assert!(matches!(
			read_response(&mut BufReader::new(fixed), 2).await,
			Err(PortmapError::Protocol { .. })
		));
		let eof = &b"HTTP/1.0 200 OK\r\n\r\nabc"[..];
		assert_eq!(
			read_response(&mut BufReader::new(eof), 3)
				.await
				.unwrap()
				.body,
			b"abc"
		);
		assert!(matches!(
			read_response(&mut BufReader::new(eof), 2).await,
			Err(PortmapError::Protocol { .. })
		));
	}

	#[test]
	fn url_resolution_is_pinned_to_the_discovered_gateway() {
		let location = Endpoint::parse("http://192.168.1.1:8080/device/root.xml", GATEWAY).unwrap();
		let endpoint = resolve(&location, None, "ctl?x=1#unused", GATEWAY).unwrap();
		assert_eq!(endpoint.target(), "/ctl?x=1");
		assert_eq!(endpoint.address, SocketAddrV4::new(GATEWAY, 8080));

		let endpoint =
			resolve(&location, Some("http://192.168.1.1/upnp/device/"), "../ctl", GATEWAY).unwrap();
		assert_eq!(endpoint.target(), "/upnp/ctl");
		assert_eq!(endpoint.address, SocketAddrV4::new(GATEWAY, 80));

		for url in [
			"https://192.168.1.1/ctl",
			"http://router.lan/ctl",
			"//192.168.1.2/ctl",
			"http://192.168.1.1@127.0.0.1/ctl",
		] {
			assert!(matches!(
				resolve(&location, None, url, GATEWAY),
				Err(PortmapError::InvalidUrl(_))
			));
		}
		assert!(matches!(
			resolve(&location, Some("http://127.0.0.1/"), "/ctl", GATEWAY),
			Err(PortmapError::InvalidUrl(_))
		));
	}

	#[tokio::test]
	async fn permanent_only_upnp_router_rejects_client_and_maps_host() {
		use std::sync::Arc;

		use parking_lot::Mutex;
		use tokio::net::TcpListener;

		let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
			.await
			.expect("bind fake router");
		let router_port = listener.local_addr().expect("router addr").port();
		let added: Arc<Mutex<Vec<(u16, u32)>>> = Arc::new(Mutex::new(Vec::new()));
		let server_added = Arc::clone(&added);

		let server = tokio::spawn(async move {
			while let Ok((mut stream, _)) = listener.accept().await {
				let added = Arc::clone(&server_added);
				tokio::spawn(async move {
					let mut reader = BufReader::new(&mut stream);
					let mut head = String::new();
					let mut content_length = 0_usize;
					loop {
						let mut line = String::new();
						if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
							return;
						}
						if let Some((k, v)) = line.split_once(':')
							&& k.eq_ignore_ascii_case("content-length")
						{
							content_length = v.trim().parse().unwrap_or(0);
						}
						let done = line == "\r\n";
						head.push_str(&line);
						if done {
							break;
						}
					}
					let mut body_bytes = vec![0; content_length];
					if content_length > 0 && reader.read_exact(&mut body_bytes).await.is_err() {
						return;
					}
					let body = String::from_utf8_lossy(&body_bytes);
					let (status, reply_body) = if head.starts_with("GET /desc.xml ") {
						(
							"200 OK",
							String::from(
								"<?xml version=\"1.0\"?\
								 ><root><device><serviceList><service><serviceType>urn:schemas-upnp-org:\
								 service:WANIPConnection:1</serviceType><controlURL>/ctl</controlURL></\
								 service></serviceList></device></root>",
							),
						)
					} else if body.contains("GetExternalIPAddress") {
						(
							"200 OK",
							String::from(
								"<?xml version=\"1.0\"?><s:Envelope><s:Body><u:\
								 GetExternalIPAddressResponse \
								 xmlns:u=\"urn:schemas-upnp-org:service:WANIPConnection:1\"\
								 ><NewExternalIPAddress>203.0.113.10</NewExternalIPAddress></u:\
								 GetExternalIPAddressResponse></s:Body></s:Envelope>",
							),
						)
					} else if body.contains("AddPortMapping") {
						let doc = parse_xml(&body).expect("valid AddPortMapping XML");
						let root = doc.root_element();
						let port: u16 = text(root, "NewExternalPort")
							.expect("port")
							.parse()
							.expect("u16");
						let duration: u32 = text(root, "NewLeaseDuration")
							.expect("duration")
							.parse()
							.expect("u32");
						if duration != 0 {
							(
								"500 Internal Server Error",
								String::from(
									"<?xml version=\"1.0\"?><s:Envelope><s:Body><s:Fault><detail><u:\
									 UPnPError><errorCode>725</\
									 errorCode><errorDescription>OnlyPermanentLeasesSupported</\
									 errorDescription></u:UPnPError></detail></s:Fault></s:Body></s:\
									 Envelope>",
								),
							)
						} else {
							added.lock().push((port, duration));
							(
								"200 OK",
								String::from(
									"<?xml version=\"1.0\"?><s:Envelope><s:Body><u:AddPortMappingResponse \
									 xmlns:u=\"urn:schemas-upnp-org:service:WANIPConnection:1\"/></s:\
									 Body></s:Envelope>",
								),
							)
						}
					} else {
						(
							"200 OK",
							String::from(
								"<?xml version=\"1.0\"?><s:Envelope><s:Body><u:DeletePortMappingResponse \
								 xmlns:u=\"urn:schemas-upnp-org:service:WANIPConnection:1\"/></s:Body></s:\
								 Envelope>",
							),
						)
					};
					let response = format!(
						"HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: \
						 close\r\n\r\n{reply_body}",
						reply_body.len()
					);
					let _ = stream.write_all(response.as_bytes()).await;
				});
			}
		});

		let location =
			Endpoint::parse(&format!("http://127.0.0.1:{router_port}/desc.xml"), Ipv4Addr::LOCALHOST)
				.expect("desc URL");

		// A client requires a finite lease: 725 is rejected and nothing is added.
		let err = map_at(
			&location,
			Ipv4Addr::LOCALHOST,
			Ipv4Addr::LOCALHOST,
			42424,
			LeasePolicy::FiniteOnly,
		)
		.await
		.err()
		.expect("client must reject permanent-only UPnP router");
		assert!(matches!(err, PortmapError::SoapFault { code: 725, .. }));
		assert!(added.lock().is_empty(), "client must not add a permanent mapping");

		// A host allows permanent leases on 725-only routers and gets its
		// mapping.
		let mapping = map_at(
			&location,
			Ipv4Addr::LOCALHOST,
			Ipv4Addr::LOCALHOST,
			42425,
			LeasePolicy::AllowPermanent,
		)
		.await
		.expect("host gets permanent mapping on 725-only router");
		assert_eq!(mapping.external, SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 10), 42425));
		assert_eq!(mapping.lifetime, Duration::ZERO);
		assert_eq!(*added.lock(), [(42425, 0)]);
		mapping.delete().await.expect("delete host mapping");

		server.abort();
	}
}
