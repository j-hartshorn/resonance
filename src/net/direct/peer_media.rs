use std::collections::HashSet;
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

pub(super) const MAX_HOSTS: usize = 8;
pub(super) const FINGERPRINT_LEN: usize = 32;
const HEADER_LEN: usize = 2;
const ADDRESS_LEN: usize = 6;
pub(super) const MAX_ENCODED_LEN: usize =
    HEADER_LEN + (MAX_HOSTS + 1) * ADDRESS_LEN + FINGERPRINT_LEN;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct PeerMedia {
    hosts: Vec<SocketAddrV4>,
    public: Option<SocketAddrV4>,
    fingerprint: [u8; FINGERPRINT_LEN],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct InvalidPeerMedia;

impl PeerMedia {
    pub(super) fn new(
        hosts: Vec<SocketAddrV4>,
        public: Option<SocketAddrV4>,
        fingerprint: [u8; FINGERPRINT_LEN],
    ) -> Result<Self, InvalidPeerMedia> {
        let public = public.filter(|public| !hosts.contains(public));
        let mut seen = HashSet::new();
        let valid = (1..=MAX_HOSTS).contains(&hosts.len())
            && hosts
                .iter()
                .chain(&public)
                .all(|address| usable(*address) && seen.insert(*address));
        if valid {
            Ok(Self {
                hosts,
                public,
                fingerprint,
            })
        } else {
            Err(InvalidPeerMedia)
        }
    }

    pub(super) fn hosts(&self) -> &[SocketAddrV4] {
        &self.hosts
    }

    pub(super) fn public(&self) -> Option<SocketAddrV4> {
        self.public
    }

    pub(super) fn fingerprint(&self) -> &[u8; FINGERPRINT_LEN] {
        &self.fingerprint
    }

    pub(super) fn candidates(&self) -> impl Iterator<Item = SocketAddr> {
        self.hosts
            .iter()
            .chain(&self.public)
            .copied()
            .map(Into::into)
    }

    pub(super) fn encode_into(&self, out: &mut Vec<u8>) {
        out.push(self.hosts.len() as u8);
        out.push(u8::from(self.public.is_some()));
        for address in self.hosts.iter().chain(&self.public) {
            out.extend_from_slice(&address.ip().octets());
            out.extend_from_slice(&address.port().to_be_bytes());
        }
        out.extend_from_slice(&self.fingerprint);
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<(Self, &[u8]), InvalidPeerMedia> {
        let (&[host_count, public_count], rest) = bytes
            .split_first_chunk::<HEADER_LEN>()
            .ok_or(InvalidPeerMedia)?;
        if usize::from(host_count) > MAX_HOSTS || public_count > 1 {
            return Err(InvalidPeerMedia);
        }
        let addresses_len = usize::from(host_count + public_count) * ADDRESS_LEN;
        let (addresses, rest) = rest
            .split_at_checked(addresses_len)
            .ok_or(InvalidPeerMedia)?;
        let (fingerprint, rest) = rest
            .split_first_chunk::<FINGERPRINT_LEN>()
            .ok_or(InvalidPeerMedia)?;
        let mut hosts: Vec<_> = addresses
            .as_chunks::<ADDRESS_LEN>()
            .0
            .iter()
            .map(|[a, b, c, d, high, low]| {
                SocketAddrV4::new(
                    Ipv4Addr::new(*a, *b, *c, *d),
                    u16::from_be_bytes([*high, *low]),
                )
            })
            .collect();
        let public = (public_count == 1).then(|| hosts.pop()).flatten();
        let decoded = Self::new(hosts, public, *fingerprint)?;
        if decoded.public != public {
            return Err(InvalidPeerMedia);
        }
        Ok((decoded, rest))
    }
}

impl fmt::Debug for PeerMedia {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PeerMedia")
            .field("hosts", &self.hosts)
            .field("public", &self.public)
            .field("fingerprint", &"<redacted>")
            .finish()
    }
}

pub(super) fn usable(address: SocketAddrV4) -> bool {
    let ip = address.ip();
    address.port() != 0
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && !ip.is_link_local()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(last: u8, port: u16) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, last), port)
    }

    fn encoded(media: &PeerMedia) -> Vec<u8> {
        let mut bytes = Vec::new();
        media.encode_into(&mut bytes);
        bytes
    }

    #[test]
    fn round_trips_in_rank_order_and_leaves_the_remainder() {
        let public = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 9), 6000);
        for media in [
            PeerMedia::new(vec![address(9, 1), address(2, 1)], Some(public), [7; 32]).unwrap(),
            PeerMedia::new(vec![address(2, 1)], None, [8; 32]).unwrap(),
            PeerMedia::new(
                (1..=8).map(|n| address(n, 1)).collect(),
                Some(public),
                [9; 32],
            )
            .unwrap(),
        ] {
            let mut bytes = encoded(&media);
            assert!(bytes.len() <= MAX_ENCODED_LEN);
            bytes.extend_from_slice(b"rest");
            assert_eq!(PeerMedia::decode(&bytes), Ok((media, b"rest".as_slice())));
        }
    }

    #[test]
    fn debug_hides_the_fingerprint() {
        let media = PeerMedia::new(vec![address(2, 1)], None, [173; 32]).unwrap();

        assert!(!format!("{media:?}").contains("173"));
    }

    #[test]
    fn a_public_address_that_is_also_a_host_is_dropped() {
        let media = PeerMedia::new(vec![address(2, 1)], Some(address(2, 1)), [0; 32]).unwrap();

        assert_eq!(media.public(), None);
    }

    #[test]
    fn unusable_duplicate_excess_and_truncated_media_is_rejected() {
        for hosts in [
            vec![],
            vec![address(2, 0)],
            vec![address(2, 1), address(2, 1)],
            vec![SocketAddrV4::new(Ipv4Addr::new(169, 254, 1, 1), 1)],
            vec![SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 1)],
            (1..=9).map(|n| address(n, 1)).collect(),
        ] {
            assert_eq!(PeerMedia::new(hosts, None, [0; 32]), Err(InvalidPeerMedia));
        }
        let bytes = encoded(&PeerMedia::new(vec![address(2, 1)], None, [0; 32]).unwrap());
        for len in 0..bytes.len() {
            assert_eq!(PeerMedia::decode(&bytes[..len]), Err(InvalidPeerMedia));
        }
        let mut excess = bytes;
        excess[1] = 2;
        assert_eq!(PeerMedia::decode(&excess), Err(InvalidPeerMedia));
    }
}
