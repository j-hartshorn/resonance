use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, ToSocketAddrs as _, UdpSocket};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::peer_media::usable;

const HEADER_LEN: usize = 20;
const ID_LEN: usize = 12;
const MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];
const BINDING_REQUEST: [u8; 2] = [0x00, 0x01];
const BINDING_SUCCESS: [u8; 2] = [0x01, 0x01];
const XOR_MAPPED_ADDRESS: [u8; 2] = [0x00, 0x20];
const BUDGET: Duration = Duration::from_secs(2);
const RESEND: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RequestId([u8; ID_LEN]);

impl RequestId {
    pub(super) fn fresh() -> Result<Self, getrandom::Error> {
        let mut id = [0; ID_LEN];
        getrandom::fill(&mut id)?;
        Ok(Self(id))
    }

    pub(super) fn request(&self) -> [u8; HEADER_LEN] {
        let mut bytes = [0; HEADER_LEN];
        bytes[..2].copy_from_slice(&BINDING_REQUEST);
        bytes[4..8].copy_from_slice(&MAGIC_COOKIE);
        bytes[8..].copy_from_slice(&self.0);
        bytes
    }

    pub(super) fn mapped_address(&self, response: &[u8]) -> Option<SocketAddrV4> {
        let (header, mut attributes) = response.split_first_chunk::<HEADER_LEN>()?;
        let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
        if header[..2] != BINDING_SUCCESS
            || header[4..8] != MAGIC_COOKIE
            || header[8..] != self.0
            || length != attributes.len()
        {
            return None;
        }
        while let Some((&[kind_high, kind_low, high, low], rest)) =
            attributes.split_first_chunk::<4>()
        {
            let length = usize::from(u16::from_be_bytes([high, low]));
            let value = rest.get(..length)?;
            if [kind_high, kind_low] == XOR_MAPPED_ADDRESS {
                let &[_, 1, port_high, port_low, a, b, c, d] = value else {
                    return None;
                };
                let [m0, m1, m2, m3] = MAGIC_COOKIE;
                let port = u16::from_be_bytes([port_high ^ m0, port_low ^ m1]);
                let ip = Ipv4Addr::new(a ^ m0, b ^ m1, c ^ m2, d ^ m3);
                return Some(SocketAddrV4::new(ip, port)).filter(|address| usable(*address));
            }
            attributes = rest.get(length.next_multiple_of(4)..)?;
        }
        None
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Observation {
    pub(super) server: Option<SocketAddr>,
    pub(super) public: Option<SocketAddrV4>,
    pub(super) differs_by_server: bool,
}

pub(super) fn observe(socket: &UdpSocket, servers: &[String]) -> io::Result<Observation> {
    observe_within(socket, servers, BUDGET)
}

fn observe_within(
    socket: &UdpSocket,
    servers: &[String],
    budget: Duration,
) -> io::Result<Observation> {
    if servers.is_empty() {
        return Ok(Observation::default());
    }
    let deadline = Instant::now() + budget;
    let servers = resolve(servers, Instant::now() + budget / 2, lookup);
    socket.set_nonblocking(false)?;
    let answers = ask(socket, &servers, deadline);
    socket.set_read_timeout(None)?;
    socket.set_nonblocking(true)?;
    let answers = answers?;
    let first = answers.iter().flatten().next();
    Ok(Observation {
        server: first.map(|(server, _)| *server),
        public: first.map(|(_, public)| *public),
        differs_by_server: answers
            .iter()
            .flatten()
            .any(|(_, public)| first.is_some_and(|(_, first)| first != public)),
    })
}

fn lookup(server: &str) -> Option<SocketAddr> {
    server.to_socket_addrs().ok()?.find(SocketAddr::is_ipv4)
}

fn resolve(
    servers: &[String],
    deadline: Instant,
    lookup: fn(&str) -> Option<SocketAddr>,
) -> Vec<SocketAddr> {
    let (sender, receiver) = mpsc::channel();
    for (index, server) in servers.iter().cloned().enumerate() {
        let sender = sender.clone();
        // Name lookup has no timeout of its own, so a slow one is abandoned with its thread.
        std::thread::spawn(move || {
            let _ = sender.send((index, lookup(&server)));
        });
    }
    drop(sender);
    let mut resolved = Vec::new();
    while let Ok((index, address)) =
        receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        resolved.extend(address.map(|address| (index, address)));
    }
    resolved.sort_unstable_by_key(|(index, _)| *index);
    resolved.into_iter().map(|(_, address)| address).collect()
}

fn ask(
    socket: &UdpSocket,
    servers: &[SocketAddr],
    mut deadline: Instant,
) -> io::Result<Vec<Option<(SocketAddr, SocketAddrV4)>>> {
    let id = RequestId::fresh().map_err(io::Error::other)?;
    let mut answers = vec![None; servers.len()];
    let mut next_send = Instant::now();
    let mut buffer = [0; 512];
    while answers.iter().any(Option::is_none) && Instant::now() < deadline {
        if Instant::now() >= next_send {
            for (server, _) in servers.iter().zip(&answers).filter(|(_, a)| a.is_none()) {
                let _ = socket.send_to(&id.request(), server);
            }
            next_send = Instant::now() + RESEND;
        }
        let wait = next_send
            .min(deadline)
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        socket.set_read_timeout(Some(wait))?;
        let Ok((len, source)) = socket.recv_from(&mut buffer) else {
            continue;
        };
        if let Some(index) = servers.iter().position(|server| *server == source)
            && let Some(public) = id.mapped_address(&buffer[..len])
        {
            if answers.iter().all(Option::is_none) {
                deadline = deadline.min(Instant::now() + RESEND);
            }
            answers[index] = Some((source, public));
        }
    }
    Ok(answers)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(crate) fn response(request: &[u8], public: SocketAddrV4) -> Vec<u8> {
        let mut bytes = vec![0x01, 0x01, 0x00, 20];
        bytes.extend_from_slice(&request[4..20]);
        bytes.extend_from_slice(&[0x80, 0x22, 0x00, 0x03, b'a', b'b', b'c', 0]);
        bytes.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
        bytes.extend_from_slice(&(public.port() ^ 0x2112).to_be_bytes());
        let cookie = u32::from_be_bytes(MAGIC_COOKIE);
        bytes.extend_from_slice(&(u32::from(*public.ip()) ^ cookie).to_be_bytes());
        bytes
    }

    pub(crate) fn server(public: SocketAddrV4) -> String {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let address = socket.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let mut buffer = [0; 64];
            while let Ok((len, source)) = socket.recv_from(&mut buffer) {
                let _ = socket.send_to(&response(&buffer[..len], public), source);
            }
        });
        address
    }

    fn silent_server() -> (UdpSocket, String) {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let address = socket.local_addr().unwrap().to_string();
        (socket, address)
    }

    fn client() -> UdpSocket {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        socket
    }

    const PUBLIC: &str = "203.0.113.7:50123";

    #[test]
    fn rfc_5769_sample_response_decodes() {
        let id = RequestId(*b"\xb7\xe7\xa7\x01\xbc\x34\xd6\x86\xfa\x87\xdf\xae");
        let sample = b"\x01\x01\x00\x3c\x21\x12\xa4\x42\xb7\xe7\xa7\x01\xbc\x34\xd6\x86\xfa\x87\xdf\xae\
            \x80\x22\x00\x0b\x74\x65\x73\x74\x20\x76\x65\x63\x74\x6f\x72\x20\x00\x20\x00\x08\x00\x01\xa1\x47\
            \xe1\x12\xa6\x43\x00\x08\x00\x14\x2b\x91\xf5\x99\xfd\x9e\x90\xc3\x8c\x74\x89\xf9\x2a\xf9\xba\x53\
            \xf0\x6b\xe7\xd7\x80\x28\x00\x04\xc0\x7d\x4c\x96";

        assert_eq!(
            id.mapped_address(sample),
            Some("192.0.2.1:32853".parse().unwrap())
        );
    }

    #[test]
    fn foreign_truncated_and_malformed_responses_are_ignored() {
        let id = RequestId([1; 12]);
        let valid = response(&id.request(), PUBLIC.parse().unwrap());
        assert_eq!(id.mapped_address(&valid), Some(PUBLIC.parse().unwrap()));
        assert_eq!(RequestId([2; 12]).mapped_address(&valid), None);
        for len in 0..valid.len() {
            assert_eq!(id.mapped_address(&valid[..len]), None);
        }
        for index in [0, 1, 3, 4] {
            let mut changed = valid.clone();
            changed[index] ^= 1;
            assert_eq!(id.mapped_address(&changed), None);
        }
    }

    #[test]
    fn the_first_server_is_authoritative_and_a_difference_is_reported() {
        let public: SocketAddrV4 = PUBLIC.parse().unwrap();
        let other = SocketAddrV4::new(*public.ip(), 50_124);
        let (first, same, different) = (server(public), server(public), server(other));

        let agreed = observe(&client(), &[first.clone(), same]).unwrap();
        assert_eq!(agreed.server, Some(first.parse().unwrap()));
        assert_eq!(agreed.public, Some(public));
        assert!(!agreed.differs_by_server);

        let strict = observe(&client(), &[first, different]).unwrap();
        assert_eq!(strict.public, Some(public));
        assert!(strict.differs_by_server);
    }

    #[test]
    fn an_unusable_answer_counts_as_no_answer() {
        let id = RequestId([1; 12]);
        for public in ["203.0.113.7:0", "0.0.0.0:5000", "169.254.0.1:5000"] {
            let answer = response(&id.request(), public.parse().unwrap());
            assert_eq!(id.mapped_address(&answer), None);
        }
        let (broken, working) = (
            server("203.0.113.7:0".parse().unwrap()),
            server(PUBLIC.parse().unwrap()),
        );
        let observed = observe(&client(), &[broken, working]).unwrap();
        assert_eq!(observed.public, Some(PUBLIC.parse().unwrap()));
        assert!(!observed.differs_by_server);
    }

    #[test]
    fn a_stalled_name_lookup_does_not_hide_the_other_server() {
        let lookup = |server: &str| {
            if server == "stalled" {
                std::thread::sleep(Duration::from_secs(5));
            }
            Some("127.0.0.1:1".parse().unwrap())
        };
        let servers = ["stalled", "quick"].map(str::to_owned);
        let started = Instant::now();

        let resolved = resolve(&servers, started + Duration::from_millis(100), lookup);

        assert_eq!(resolved.len(), 1);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn silence_is_bounded_and_the_socket_is_nonblocking_again() {
        let budget = Duration::from_millis(100);
        let (_socket, silent) = silent_server();
        let client = client();
        let started = Instant::now();

        let nothing = observe_within(&client, std::slice::from_ref(&silent), budget).unwrap();
        assert_eq!(nothing, Observation::default());
        let unresolved = observe_within(&client, &["no-port".to_owned()], budget).unwrap();
        assert_eq!(unresolved, Observation::default());
        assert!(started.elapsed() < budget * 5);
        assert_eq!(
            client.recv_from(&mut [0; 1]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        let started = Instant::now();
        let answered = server(PUBLIC.parse().unwrap());
        let one = observe(&client, &[silent, answered]).unwrap();
        assert_eq!(one.public, Some(PUBLIC.parse().unwrap()));
        assert!(started.elapsed() < RESEND * 2);
    }
}
