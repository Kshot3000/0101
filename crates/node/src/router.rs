//! Asks the router at home to let other nodes in.
//!
//! A home router drops calls from outside unless someone tells it which computer
//! they are for. There are two common ways to ask, and many routers know only one:
//!
//! - NAT-PMP ([RFC 6886]), two small packets. The router is assumed at the first
//!   or last address of the network, because systems tell its address each in
//!   their own way.
//! - UPnP, where the router is found by asking everyone at home, and then talks
//!   HTTP and XML. Only the few parts of those that are needed are read here.
//!
//! What comes back is limited in size and time, and a device can only make us
//! talk to itself. The router forgets the wish after an hour, unless it is
//! repeated.
//!
//! [RFC 6886]: https://www.rfc-editor.org/rfc/rfc6886

use std::{
    io::{self, ErrorKind, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket},
    sync::Arc,
    time::{Duration, Instant},
};

use thiserror::Error;

use crate::{book::group, peer::Timed};

/// How long the router keeps the port open, in seconds.
const LEASE: u32 = 60 * 60;
/// How often to ask for another port if the last one is taken.
const PORTS_TO_TRY: usize = 4;

const PMP_PORT: u16 = 5351;
/// How long to wait for an answer before asking again. Packets can get lost.
const PMP_WAITS_MS: [u64; 3] = [250, 500, 1_000];

const SEARCH_AT: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(239, 255, 255, 250)), 1900);
/// Devices spread their answers over up to two seconds.
const SEARCH_TIME: Duration = Duration::from_secs(3);
/// How many devices to talk to.
const MAX_DEVICES: usize = 8;
const CONNECT_TIME: Duration = Duration::from_secs(2);
const HTTP_TIME: Duration = Duration::from_secs(5);
/// Descriptions of routers take up a few kilobytes.
const MAX_HTTP_BYTES: u64 = 256 * 1024;

/// What a router says when the port already leads to another computer.
const PORT_IS_TAKEN: u32 = 718;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RouterError {
    #[error("this computer is not behind a home router")]
    NotAtHome,
    #[error("no router answered")]
    NoAnswer,
    #[error("the router refused (error {0})")]
    Refused(u32),
    /// Many providers put a router of their own in front of their customers.
    #[error("the router has no public address of its own, only {0}")]
    NotPublic(Ipv4Addr),
}

/// The home network, and where to look for its router.
pub struct Home {
    /// The address of this computer.
    local: Ipv4Addr,
    gateways: Vec<SocketAddr>,
    search_at: SocketAddr,
}

/// A port of the router that leads to this computer.
#[derive(Debug, PartialEq, Eq)]
pub struct Opening {
    way: Way,
    local: Ipv4Addr,
    local_port: u16,
    /// Where others can connect. Not every router tells its address.
    pub address: Option<Ipv4Addr>,
    pub port: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Way {
    Pmp(SocketAddr),
    Upnp(Service),
}

/// The part of a UPnP router that opens ports.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Service {
    router: SocketAddr,
    path: String,
    kind: String,
}

impl Home {
    /// Fails if this computer has a public address, or none.
    pub fn find() -> Result<Self, RouterError> {
        // This sends nothing. It only shows which address the system would use
        // to reach the internet.
        let local = || -> io::Result<_> {
            let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
            socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9))?;
            socket.local_addr()
        };
        match local().map(|at| at.ip()) {
            Ok(IpAddr::V4(local)) if group(local.into()).is_none() && !local.is_loopback() => {
                let [a, b, c, _] = local.octets();
                let gateways = [1, 254].map(|d| ([a, b, c, d], PMP_PORT).into()).to_vec();
                Ok(Self { local, gateways, search_at: SEARCH_AT })
            }
            _ => Err(RouterError::NotAtHome),
        }
    }

    /// The address of this computer in the home network.
    pub fn local(&self) -> Ipv4Addr {
        self.local
    }

    /// Asks the router to send calls for one of its ports to `local_port` here.
    /// `port` is the one we would like.
    pub fn open(&self, local_port: u16, port: u16) -> Result<Opening, RouterError> {
        let mut result = Err(RouterError::NoAnswer);
        for way in self.ways() {
            match self.open_through(way, local_port, port) {
                Ok(opening) => match opening.address {
                    Some(address) if !is_public(address) => {
                        opening.close();
                        result = Err(RouterError::NotPublic(address));
                    }
                    _ => return Ok(opening),
                },
                // Any other error says more.
                Err(RouterError::NoAnswer) => {}
                Err(error) => result = Err(error),
            }
        }
        result
    }

    /// The second way is looked for only if the first does not work.
    fn ways(&self) -> impl Iterator<Item = Way> {
        let pmp = self.gateways.iter().map(|gateway| Way::Pmp(*gateway));
        pmp.chain(std::iter::once_with(|| self.search().unwrap_or_default()).flatten())
    }

    fn open_through(&self, way: Way, local_port: u16, port: u16) -> Result<Opening, RouterError> {
        let mut opening = Opening { way, local: self.local, local_port, address: None, port };
        let mut result = Err(RouterError::NoAnswer);
        for _ in 0..PORTS_TO_TRY {
            result = opening.ask();
            if result != Err(RouterError::Refused(PORT_IS_TAKEN)) {
                break;
            }
            let mut random = [0; 2];
            getrandom::fill(&mut random).map_err(|_| RouterError::NoAnswer)?;
            opening.port = 1 << 15 | u16::from_le_bytes(random);
        }
        result.map(|()| opening)
    }

    /// Asks all devices at home for routers, and those for the service that opens
    /// ports.
    fn search(&self) -> io::Result<Vec<Way>> {
        let socket = UdpSocket::bind((self.local, 0))?;
        for kind in ["InternetGatewayDevice:1", "InternetGatewayDevice:2"] {
            let request = format!(
                "M-SEARCH * HTTP/1.1\r\nHOST: {}\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\n\
                 ST: urn:schemas-upnp-org:device:{kind}\r\n\r\n",
                self.search_at
            );
            socket.send_to(request.as_bytes(), self.search_at)?;
        }
        let end = Instant::now() + SEARCH_TIME;
        let (mut asked, mut found) = (Vec::new(), Vec::new());
        let mut buffer = [0; 2_048];
        while asked.len() < MAX_DEVICES {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            socket.set_read_timeout(Some(left))?;
            let (len, from) = match socket.recv_from(&mut buffer) {
                Ok(answer) => answer,
                Err(error) if is_timeout(&error) => break,
                // Windows reports here if an earlier packet did not arrive.
                Err(_) => continue,
            };
            if group(from.ip()).is_some() {
                continue;
            }
            let answer = String::from_utf8_lossy(&buffer[..len]);
            let Some((port, path)) = header(&answer, "location").and_then(split_url) else {
                continue;
            };
            let place = (SocketAddr::new(from.ip(), port), path.to_owned());
            if asked.contains(&place) {
                continue;
            }
            let (router, path) = &place;
            let services = http(*router, "GET", path, "", "").map(|(_, text)| services(&text));
            for (kind, path) in services.unwrap_or_default() {
                found.push(Way::Upnp(Service { router: *router, path, kind }));
            }
            asked.push(place);
            if !found.is_empty() {
                break;
            }
        }
        Ok(found)
    }
}

impl Opening {
    fn ask(&mut self) -> Result<(), RouterError> {
        match &self.way {
            Way::Pmp(gateway) => {
                let (port, address) = pmp_open(*gateway, self.local_port, self.port)?;
                (self.port, self.address) = (port, address);
            }
            Way::Upnp(service) => {
                service.open(self.local, self.local_port, self.port)?;
                self.address = service.address();
            }
        }
        Ok(())
    }

    /// Asks the router to close the port again. If that fails, it does so itself
    /// after a while.
    pub fn close(&self) {
        // Nothing can be done about errors.
        let _ = match &self.way {
            Way::Pmp(gateway) => pmp(*gateway, &pmp_request(self.local_port, 0, 0)).map(|_| ()),
            Way::Upnp(service) => {
                let port = format!(
                    "<NewRemoteHost></NewRemoteHost><NewExternalPort>{}</NewExternalPort>\
                     <NewProtocol>TCP</NewProtocol>",
                    self.port
                );
                service.call("DeletePortMapping", &port).map(|_| ())
            }
        };
    }
}

// NAT-PMP.

fn pmp_open(
    gateway: SocketAddr,
    local_port: u16,
    port: u16,
) -> Result<(u16, Option<Ipv4Addr>), RouterError> {
    let answer = pmp(gateway, &pmp_request(local_port, port, LEASE))?;
    // It may have chosen another port.
    let port = answer.get(10..12).map(|port| u16::from_be_bytes([port[0], port[1]]));
    let port = port.filter(|port| *port != 0).ok_or(RouterError::NoAnswer)?;
    let address = pmp(gateway, &[0, 0]).ok();
    let address = address.and_then(|answer| <[u8; 4]>::try_from(answer.get(8..12)?).ok());
    Ok((port, address.map(Ipv4Addr::from)))
}

/// With no time at all, the router closes the port.
fn pmp_request(local_port: u16, port: u16, seconds: u32) -> [u8; 12] {
    let mut request = [0; 12];
    // Version 0, and 2 stands for TCP.
    request[1] = 2;
    request[4..6].copy_from_slice(&local_port.to_be_bytes());
    request[6..8].copy_from_slice(&port.to_be_bytes());
    request[8..].copy_from_slice(&seconds.to_be_bytes());
    request
}

fn pmp(gateway: SocketAddr, request: &[u8]) -> Result<Vec<u8>, RouterError> {
    let ask = |wait| -> io::Result<Option<Vec<u8>>> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        // From now on, only its answers arrive.
        socket.connect(gateway)?;
        socket.set_read_timeout(Some(wait))?;
        socket.send(request)?;
        let mut answer = [0; 64];
        let len = socket.recv(&mut answer)?;
        let fits = len >= 8 && answer[0] == 0 && answer[1] == request[1] | 128;
        Ok(fits.then(|| answer[..len].to_vec()))
    };
    for wait in PMP_WAITS_MS.map(Duration::from_millis) {
        match ask(wait) {
            Ok(Some(answer)) => match u16::from_be_bytes([answer[2], answer[3]]) {
                0 => return Ok(answer),
                error => return Err(RouterError::Refused(error.into())),
            },
            Err(error) if is_timeout(&error) => {}
            // Nobody is there, or it speaks something else.
            _ => return Err(RouterError::NoAnswer),
        }
    }
    Err(RouterError::NoAnswer)
}

// UPnP.

impl Service {
    fn open(&self, local: Ipv4Addr, local_port: u16, port: u16) -> Result<(), RouterError> {
        let ask = |seconds: u32| {
            let mapping = format!(
                "<NewRemoteHost></NewRemoteHost><NewExternalPort>{port}</NewExternalPort>\
                 <NewProtocol>TCP</NewProtocol><NewInternalPort>{local_port}</NewInternalPort>\
                 <NewInternalClient>{local}</NewInternalClient><NewEnabled>1</NewEnabled>\
                 <NewPortMappingDescription>0101 node</NewPortMappingDescription>\
                 <NewLeaseDuration>{seconds}</NewLeaseDuration>"
            );
            self.call("AddPortMapping", &mapping).map(|_| ())
        };
        match ask(LEASE) {
            // Some routers only open ports for good, and not all of them say so.
            Err(RouterError::Refused(error)) if error != PORT_IS_TAKEN => ask(0),
            result => result,
        }
    }

    fn address(&self) -> Option<Ipv4Addr> {
        let answer = self.call("GetExternalIPAddress", "").ok()?;
        tag(&answer, "NewExternalIPAddress")?.trim().parse().ok()
    }

    fn call(&self, action: &str, arguments: &str) -> Result<String, RouterError> {
        let kind = &self.kind;
        let body = format!(
            "<?xml version=\"1.0\"?>\r\n\
             <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
             s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
             <u:{action} xmlns:u=\"{kind}\">{arguments}</u:{action}></s:Body></s:Envelope>\r\n"
        );
        let headers = format!(
            "Content-Type: text/xml; charset=\"utf-8\"\r\nSOAPAction: \"{kind}#{action}\"\r\n"
        );
        match http(self.router, "POST", &self.path, &headers, &body) {
            Ok((200, answer)) => Ok(answer),
            Ok((status, answer)) => {
                let error = tag(&answer, "errorCode").and_then(|code| code.trim().parse().ok());
                Err(RouterError::Refused(error.unwrap_or(status)))
            }
            Err(_) => Err(RouterError::NoAnswer),
        }
    }
}

/// The kind and the path of each service that opens ports, from the description
/// of a router.
fn services(description: &str) -> Vec<(String, String)> {
    let blocks = description.split("<service>").skip(1);
    let service = |block: &str| {
        let kind = tag(block, "serviceType")?.trim();
        let name = kind.strip_prefix("urn:schemas-upnp-org:service:")?;
        let (name, version) = name.split_once(':')?;
        let fits = matches!(name, "WANIPConnection" | "WANPPPConnection")
            && version.bytes().all(|byte| byte.is_ascii_digit());
        let url = tag(block, "controlURL")?.trim().replace("&amp;", "&");
        let path = match split_url(&url) {
            Some((_, path)) => path.to_owned(),
            None => format!("/{}", url.trim_start_matches('/')),
        };
        (fits && is_path(&path)).then(|| (kind.to_owned(), path))
    };
    blocks.filter_map(service).collect()
}

/// What stands between a tag and its end.
fn tag<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let start = format!("<{name}");
    let rest = text.split(&start).skip(1).find(|rest| rest.starts_with(['>', ' ']))?;
    let (_, rest) = rest.split_once('>')?;
    Some(rest.split_once(&format!("</{name}>"))?.0)
}

/// The port and path of an `http` address. Who it leads to does not matter,
/// because we only talk to the device that sent it.
fn split_url(url: &str) -> Option<(u16, &str)> {
    let start = url.get(..7).filter(|start| start.eq_ignore_ascii_case("http://"))?;
    let rest = &url[start.len()..];
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let port = match host.rsplit_once(':') {
        Some((_, port)) => port.parse().ok()?,
        None => 80,
    };
    let path = if path.is_empty() { "/" } else { path };
    is_path(path).then_some((port, path))
}

/// Whether this can stand in the first line of a request.
fn is_path(path: &str) -> bool {
    path.starts_with('/') && path.bytes().all(|byte| byte.is_ascii_graphic())
}

fn header<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let lines = text.split("\r\n").skip(1).take_while(|line| !line.is_empty());
    let mut fields = lines.filter_map(|line| line.split_once(':'));
    fields.find(|(field, _)| field.trim().eq_ignore_ascii_case(name)).map(|(_, value)| value.trim())
}

/// Returns the status and the content.
fn http(
    router: SocketAddr,
    method: &str,
    path: &str,
    headers: &str,
    body: &str,
) -> io::Result<(u32, String)> {
    let stream = TcpStream::connect_timeout(&router, CONNECT_TIME)?;
    let mut stream = Timed::new(Arc::new(stream), HTTP_TIME);
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {router}\r\nConnection: close\r\n{headers}\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes())?;

    let mut data = Vec::new();
    let mut part = [0; 4_096];
    let mut stream = stream.take(MAX_HTTP_BYTES);
    loop {
        // Some routers do not end the connection.
        if let Some(answer) = read_answer(&data, false) {
            return Ok(answer);
        }
        match stream.read(&mut part)? {
            0 => return read_answer(&data, true).ok_or(ErrorKind::InvalidData.into()),
            len => data.extend_from_slice(&part[..len]),
        }
    }
}

/// Reads an answer, if it is complete. `has_ended` says that nothing follows.
fn read_answer(data: &[u8], has_ended: bool) -> Option<(u32, String)> {
    let end = data.windows(4).position(|bytes| bytes == b"\r\n\r\n")? + 4;
    let head = String::from_utf8_lossy(&data[..end]);
    let status = head.split(' ').nth(1)?.parse().ok()?;
    let body = &data[end..];
    let is_chunked = header(&head, "transfer-encoding")
        .is_some_and(|encoding| encoding.eq_ignore_ascii_case("chunked"));
    let body = if is_chunked {
        join_chunks(body)?
    } else {
        match header(&head, "content-length").and_then(|len| len.parse().ok()) {
            Some(len) => body.get(..len)?.to_vec(),
            None => has_ended.then(|| body.to_vec())?,
        }
    };
    Some((status, String::from_utf8_lossy(&body).into_owned()))
}

fn join_chunks(mut data: &[u8]) -> Option<Vec<u8>> {
    let mut whole = Vec::new();
    loop {
        let end = data.windows(2).position(|bytes| bytes == b"\r\n")?;
        let line = std::str::from_utf8(&data[..end]).ok()?;
        let len = usize::from_str_radix(line.split(';').next()?.trim(), 16).ok()?;
        if len == 0 {
            return Some(whole);
        }
        let rest = &data[end + 2..];
        whole.extend_from_slice(rest.get(..len)?);
        data = rest.get(len..)?.strip_prefix(b"\r\n")?;
    }
}

fn is_public(address: Ipv4Addr) -> bool {
    !address.is_unspecified() && group(address.into()).is_some()
}

fn is_timeout(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, net::TcpListener, sync::Mutex, thread};

    use super::*;
    use crate::peer::lock;

    const PUBLIC: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 5);
    const KIND: &str = "urn:schemas-upnp-org:service:WANIPConnection:1";

    /// A router on this computer that knows both ways to ask.
    struct Fake {
        /// Which computer and port each open port leads to, and for how long.
        open: Mutex<BTreeMap<u16, (String, u16, u32)>>,
        address: Ipv4Addr,
        only_forever: bool,
        chunked: bool,
        refuses: bool,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                open: Mutex::default(),
                address: PUBLIC,
                only_forever: false,
                chunked: false,
                refuses: false,
            }
        }

        fn change(
            &self,
            port: u16,
            to: Option<(String, u16, u32)>,
        ) -> Result<(), (u16, &'static str)> {
            let mut open = lock(&self.open);
            let is_other = |now: &(String, u16, u32)| to.as_ref().is_some_and(|to| now.0 != to.0);
            if self.refuses {
                return Err((2, "606"));
            }
            if open.get(&port).is_some_and(is_other) {
                return Err((4, "718"));
            }
            match to {
                Some((_, _, lease)) if lease != 0 && self.only_forever => return Err((4, "725")),
                Some(to) => open.insert(port, to),
                None => open.remove(&port),
            };
            Ok(())
        }

        /// Starts to answer NAT-PMP.
        fn pmp(self: &Arc<Self>) -> SocketAddr {
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            let at = socket.local_addr().unwrap();
            let fake = self.clone();
            thread::spawn(move || {
                let mut request = [0; 64];
                let mut is_lost = false;
                loop {
                    let (len, from) = socket.recv_from(&mut request).unwrap();
                    // Every other packet gets lost.
                    is_lost = !is_lost;
                    if is_lost {
                        continue;
                    }
                    let mut answer = vec![0, request[1] | 128, 0, 0, 0, 0, 0, 9];
                    if len == 2 {
                        answer.extend(fake.address.octets());
                    } else {
                        let number = |at: usize| u16::from_be_bytes([request[at], request[at + 1]]);
                        let (inside, mut port) = (number(4), number(6));
                        let lease = u32::from_be_bytes(request[8..12].try_into().unwrap());
                        let result = if lease == 0 {
                            lock(&fake.open).retain(|_, to| to.0 != "127.0.0.1" || to.1 != inside);
                            Ok(())
                        } else {
                            // This one picks another port on its own.
                            if lock(&fake.open).get(&port).is_some_and(|to| to.0 != "127.0.0.1") {
                                port += 1;
                            }
                            fake.change(port, Some(("127.0.0.1".into(), inside, lease)))
                        };
                        answer[3] = result.err().map_or(0, |(error, _)| error as u8);
                        answer.extend(inside.to_be_bytes());
                        answer.extend(port.to_be_bytes());
                        answer.extend(lease.to_be_bytes());
                    }
                    socket.send_to(&answer, from).unwrap();
                }
            });
            at
        }

        /// Starts to answer UPnP.
        fn upnp(self: &Arc<Self>) -> SocketAddr {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let web = listener.local_addr().unwrap().port();
            let fake = self.clone();
            thread::spawn(move || {
                for stream in listener.incoming() {
                    fake.answer(stream.unwrap());
                }
            });
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            let at = socket.local_addr().unwrap();
            thread::spawn(move || {
                let mut request = [0; 1_024];
                loop {
                    let (len, from) = socket.recv_from(&mut request).unwrap();
                    assert!(request[..len].starts_with(b"M-SEARCH * HTTP/1.1\r\n"));
                    // A lamp, and a router that names somebody else's address.
                    for location in ["nonsense", &format!("http://198.51.100.7:{web}/a.xml")] {
                        let answer = format!("HTTP/1.1 200 OK\r\nLocation: {location}\r\n\r\n");
                        socket.send_to(answer.as_bytes(), from).unwrap();
                    }
                }
            });
            at
        }

        fn answer(&self, mut stream: TcpStream) {
            let mut data = Vec::new();
            let request = loop {
                let mut part = [0; 100];
                let len = stream.read(&mut part).unwrap();
                data.extend_from_slice(&part[..len]);
                let text = String::from_utf8(data.clone()).unwrap();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let len: usize = header(head, "content-length").unwrap().parse().unwrap();
                    if body.len() == len {
                        break text;
                    }
                }
            };
            let number = |name| tag(&request, name).unwrap().parse::<u32>().unwrap();
            let action = header(&request, "soapaction").map(|action| action.trim_matches('"'));
            let result = match action.map(|action| action.strip_prefix(KIND).unwrap()) {
                None => {
                    assert!(request.starts_with("GET /a.xml HTTP/1.1\r\n"));
                    Ok("<service><serviceType>urn:x:service:Other:1</serviceType></service>\
                        <service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1\
                        </serviceType><controlURL>/ctl?a=1&amp;b=2</controlURL></service>"
                        .to_owned())
                }
                Some("#GetExternalIPAddress") => {
                    Ok(format!("<NewExternalIPAddress>{}</NewExternalIPAddress>", self.address))
                }
                Some("#AddPortMapping") => {
                    assert!(request.starts_with("POST /ctl?a=1&b=2 HTTP/1.1\r\n"));
                    assert_eq!(tag(&request, "NewProtocol"), Some("TCP"));
                    let to = tag(&request, "NewInternalClient").unwrap().to_owned();
                    let to = (to, number("NewInternalPort") as u16, number("NewLeaseDuration"));
                    self.change(number("NewExternalPort") as u16, Some(to)).map(|()| String::new())
                }
                Some("#DeletePortMapping") => {
                    self.change(number("NewExternalPort") as u16, None).map(|()| String::new())
                }
                Some(other) => panic!("{other}"),
            };
            let (status, body) = match result {
                Ok(body) => ("200 OK", body),
                Err((_, code)) => ("500 Error", format!("<errorCode>{code}</errorCode>")),
            };
            let answer = if self.chunked {
                let (a, b) = body.split_at(body.len() / 2);
                let chunk = |part: &str| match part.len() {
                    0 => String::new(),
                    len => format!("{len:x}\r\n{part}\r\n"),
                };
                format!("Transfer-Encoding: chunked\r\n\r\n{}{}0\r\n\r\n", chunk(a), chunk(b))
            } else {
                format!("Content-Length: {}\r\n\r\n{body}", body.len())
            };
            // Not ended on purpose, as some routers do.
            stream.write_all(format!("HTTP/1.1 {status}\r\n{answer}").as_bytes()).unwrap();
            thread::spawn(move || stream.read(&mut [0; 1]));
        }
    }

    fn home(gateways: Vec<SocketAddr>, search_at: Option<SocketAddr>) -> Home {
        let nobody = "127.0.0.1:9".parse().unwrap();
        Home { local: Ipv4Addr::LOCALHOST, gateways, search_at: search_at.unwrap_or(nobody) }
    }

    /// The two ways to ask the same router.
    fn homes(fake: &Arc<Fake>) -> [Home; 2] {
        [home(vec![fake.pmp()], None), home(Vec::new(), Some(fake.upnp()))]
    }

    #[test]
    fn both_ways_open_and_close_a_port() {
        for chunked in [false, true] {
            let fake = Arc::new(Fake { chunked, ..Fake::new() });
            for home in homes(&fake) {
                let opening = home.open(10_102, 10_102).unwrap();
                assert_eq!((opening.address, opening.port), (Some(PUBLIC), 10_102));
                let here = ("127.0.0.1".to_owned(), 10_102, LEASE);
                assert_eq!(*lock(&fake.open), BTreeMap::from([(10_102, here)]));
                // It is asked again before the time is over.
                assert_eq!(home.open(10_102, 10_102).unwrap(), opening);
                opening.close();
                assert!(lock(&fake.open).is_empty());
            }
        }
    }

    #[test]
    fn a_port_of_another_computer_is_left_alone() {
        let fake = Arc::new(Fake::new());
        let other = ("192.168.1.9".to_owned(), 10_102, LEASE);
        lock(&fake.open).insert(10_102, other.clone());
        for home in homes(&fake) {
            let opening = home.open(10_102, 10_102).unwrap();
            assert_ne!(opening.port, 10_102);
            assert_eq!(lock(&fake.open)[&opening.port].1, 10_102);
            opening.close();
            assert_eq!(*lock(&fake.open), BTreeMap::from([(10_102, other.clone())]));
        }
    }

    #[test]
    fn some_routers_only_open_ports_for_good() {
        let fake = Arc::new(Fake { only_forever: true, ..Fake::new() });
        let home = home(Vec::new(), Some(fake.upnp()));
        let opening = home.open(10_102, 10_102).unwrap();
        assert_eq!(lock(&fake.open)[&10_102].2, 0);
        opening.close();
        assert!(lock(&fake.open).is_empty());
    }

    #[test]
    fn the_reason_is_clear_if_it_does_not_work() {
        let fake = Arc::new(Fake { refuses: true, ..Fake::new() });
        let [pmp, upnp] = homes(&fake);
        assert_eq!(pmp.open(1, 1), Err(RouterError::Refused(2)));
        assert_eq!(upnp.open(1, 1), Err(RouterError::Refused(606)));

        // The provider has a router of its own.
        let address = Ipv4Addr::new(100, 64, 1, 2);
        let fake = Arc::new(Fake { address, ..Fake::new() });
        for home in homes(&fake) {
            assert_eq!(home.open(1, 1), Err(RouterError::NotPublic(address)));
            assert!(lock(&fake.open).is_empty());
        }
        assert_eq!(home(Vec::new(), None).open(1, 1), Err(RouterError::NoAnswer));
    }

    #[test]
    fn addresses_from_devices_cannot_do_harm() {
        assert_eq!(split_url("http://1.2.3.4:5000/a?b"), Some((5_000, "/a?b")));
        assert_eq!(split_url("HTTP://router"), Some((80, "/")));
        for url in ["", "ftp://a/", "http://a:b/", "http://a/\r\nX: y", "http://a/ü", "httpü://a"]
        {
            assert_eq!(split_url(url), None, "{url}");
        }
        let service = |kind: &str, url: &str| {
            services(&format!(
                "<service><serviceType>{kind}</serviceType><controlURL>{url}</controlURL></service>"
            ))
        };
        assert_eq!(service(KIND, "a/b"), [(KIND.to_owned(), "/a/b".to_owned())]);
        assert_eq!(service(KIND, "http://a:1/b"), [(KIND.to_owned(), "/b".to_owned())]);
        assert!(service(KIND, "a b").is_empty());
        assert!(service(&format!("{KIND}\"\r\nX: y"), "/").is_empty());
    }

    #[test]
    fn incomplete_answers_are_noticed() {
        let whole = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: Chunked\r\n\r\n3;x\r\nabc\r\n0\r\n\r\n";
        assert_eq!(read_answer(whole, false), Some((200, "abc".into())));
        for len in 0..whole.len() - 4 {
            assert_eq!(read_answer(&whole[..len], true), None);
        }
        let huge = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nabc";
        assert_eq!(read_answer(huge, true), None);
        let open = b"HTTP/1.0 404 No\r\n\r\nabc";
        assert_eq!(read_answer(open, false), None);
        assert_eq!(read_answer(open, true), Some((404, "abc".into())));
    }
}
