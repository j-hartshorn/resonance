use std::fmt;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit as _, Mac as _};
use sha2::Sha256;
use str0m::IceCreds;
use str0m::crypto::from_feature_flags;
use str0m::ice::StunMessage;
#[cfg(test)]
use str0m::ice::TransId;

use super::Role;
use super::capability::Capability;
use super::peer_media::{MAX_ENCODED_LEN, PeerMedia};
use super::sdp::Mids;

const PREFIX: &str = "resonance://reply/";
const VERSION: u8 = 1;
const NONCE_LEN: usize = 16;
const TAG_LEN: usize = 16;
const MAX_PAYLOAD_LEN: usize = 1 + NONCE_LEN + Mids::LEN + MAX_ENCODED_LEN + TAG_LEN;
pub(super) const MAX_REPLY_LEN: usize = PREFIX.len() + (MAX_PAYLOAD_LEN * 4).div_ceil(3);

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Reply {
    nonce: [u8; NONCE_LEN],
    mids: Mids,
    media: PeerMedia,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct InvalidReply;

impl Reply {
    pub(super) fn new(nonce: [u8; NONCE_LEN], mids: Mids, media: PeerMedia) -> Self {
        Self { nonce, mids, media }
    }

    pub(super) fn fresh_nonce() -> Result<[u8; NONCE_LEN], getrandom::Error> {
        let mut nonce = [0; NONCE_LEN];
        getrandom::fill(&mut nonce)?;
        Ok(nonce)
    }

    pub(super) fn mids(&self) -> &Mids {
        &self.mids
    }

    pub(super) fn media(&self) -> &PeerMedia {
        &self.media
    }

    pub(super) fn credentials(&self, link: &Capability, role: Role) -> IceCreds {
        credentials(link, &self.nonce, role)
    }

    pub(super) fn encode(&self, link: &Capability) -> String {
        let mut payload = vec![VERSION];
        payload.extend_from_slice(&self.nonce);
        payload.extend_from_slice(self.mids.as_bytes());
        self.media.encode_into(&mut payload);
        let tag = authenticator(link, &payload).finalize().into_bytes();
        payload.extend_from_slice(&tag[..TAG_LEN]);
        format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(payload))
    }

    pub(super) fn parse(text: &str, link: &Capability) -> Result<Self, InvalidReply> {
        if text.len() > MAX_REPLY_LEN {
            return Err(InvalidReply);
        }
        let encoded = text.strip_prefix(PREFIX).ok_or(InvalidReply)?;
        let payload = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| InvalidReply)?;
        let (body, tag) = payload.split_last_chunk::<TAG_LEN>().ok_or(InvalidReply)?;
        authenticator(link, body)
            .verify_truncated_left(tag)
            .map_err(|_| InvalidReply)?;
        let (&[version], body) = body.split_first_chunk().ok_or(InvalidReply)?;
        let (nonce, body) = body.split_first_chunk().ok_or(InvalidReply)?;
        let (mids, body) = body.split_first_chunk().ok_or(InvalidReply)?;
        let (media, rest) = PeerMedia::decode(body).map_err(|_| InvalidReply)?;
        if version != VERSION || !rest.is_empty() {
            return Err(InvalidReply);
        }
        Ok(Self {
            nonce: *nonce,
            mids: Mids::from_bytes(*mids).ok_or(InvalidReply)?,
            media,
        })
    }
}

impl fmt::Debug for Reply {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Reply(<redacted>)")
    }
}

pub(super) fn credentials(link: &Capability, nonce: &[u8; NONCE_LEN], role: Role) -> IceCreds {
    let label: &[u8] = match role {
        Role::Minter => b"reply/ice/minter/",
        Role::Joiner => b"reply/ice/joiner/",
    };
    let bytes: [u8; 24] = link.derive(&[label, nonce].concat());
    let hex = |bytes: &[u8]| bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    IceCreds {
        ufrag: hex(&bytes[..8]),
        pass: hex(&bytes[8..]),
    }
}

pub(super) fn is_authenticated_contact(
    datagram: &[u8],
    local: &IceCreds,
    remote: &IceCreds,
) -> bool {
    let provider = from_feature_flags().sha1_hmac_provider;
    StunMessage::parse(datagram).is_ok_and(|message| {
        message.is_binding_request()
            && message.split_username() == Some((local.ufrag.as_str(), remote.ufrag.as_str()))
            && message.verify(local.pass.as_bytes(), |key, parts| {
                provider.sha1_hmac(key, parts)
            })
    })
}

fn authenticator(link: &Capability, body: &[u8]) -> Hmac<Sha256> {
    let key: [u8; 32] = link.derive(b"reply/tag");
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).expect("HMAC accepts any key length");
    mac.update(b"resonance/reply/v1\0");
    mac.update(link.to_uri().as_bytes());
    mac.update(b"\0");
    mac.update(body);
    mac
}

#[cfg(test)]
pub(super) fn contact_request(username: (&str, &str), password: &str) -> Vec<u8> {
    let provider = from_feature_flags().sha1_hmac_provider;
    let username = format!("{}:{}", username.0, username.1);
    let mut buffer = [0; 512];
    let len = StunMessage::binding_request(&username, TransId::new(), true, 1, 1, false)
        .to_bytes(Some(password.as_bytes()), &mut buffer, |key, parts| {
            provider.sha1_hmac(key, parts)
        })
        .unwrap();
    buffer[..len].to_vec()
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddrV4};

    use super::*;

    fn media(last: u8) -> PeerMedia {
        let host = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, last), 5000);
        let public = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, last), 6000);
        PeerMedia::new(vec![host], Some(public), [last; 32]).unwrap()
    }

    fn link(last: u8) -> Capability {
        let endpoint = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, last), 4000);
        Capability::mint([endpoint], media(last)).unwrap()
    }

    fn reply() -> Reply {
        Reply::new([3; 16], Mids::from_bytes(*b"abcXYZ").unwrap(), media(7))
    }

    #[test]
    fn round_trips_only_with_the_link_it_was_made_for() {
        let link_a = link(1);
        let text = reply().encode(&link_a);

        assert!(text.starts_with("resonance://reply/"));
        assert!(
            text.len() <= 150,
            "typical reply is {} characters",
            text.len()
        );
        assert_eq!(Reply::parse(&text, &link_a), Ok(reply()));
        assert_eq!(Reply::parse(&text, &link(1)), Err(InvalidReply));
        assert_eq!(Reply::parse(&text, &link(2)), Err(InvalidReply));
    }

    #[test]
    fn every_changed_character_is_refused() {
        let link = link(1);
        let text = reply().encode(&link);
        for index in PREFIX.len()..text.len() {
            let mut changed = text.clone().into_bytes();
            changed[index] = if changed[index] == b'A' { b'B' } else { b'A' };
            assert_eq!(
                Reply::parse(std::str::from_utf8(&changed).unwrap(), &link),
                Err(InvalidReply)
            );
        }
        for malformed in [
            "",
            "resonance://reply/",
            "resonance://join/AAAA",
            &text[1..],
        ] {
            assert_eq!(Reply::parse(malformed, &link), Err(InvalidReply));
        }
    }

    #[test]
    fn largest_reply_fits_the_limit() {
        let hosts = (1..=8)
            .map(|last| SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, last), 65_535))
            .collect();
        let public = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 1), 65_535);
        let media = PeerMedia::new(hosts, Some(public), [255; 32]).unwrap();
        let link = link(1);
        let text = Reply::new([255; 16], *reply().mids(), media).encode(&link);

        assert_eq!(text.len(), MAX_REPLY_LEN);
        assert!(Reply::parse(&text, &link).is_ok());
    }

    #[test]
    fn credentials_differ_by_role_nonce_and_link_and_debug_is_redacted() {
        let (link_a, link_b) = (link(1), link(1));
        let joiner = credentials(&link_a, &[1; 16], Role::Joiner);
        for other in [
            credentials(&link_a, &[1; 16], Role::Minter),
            credentials(&link_a, &[2; 16], Role::Joiner),
            credentials(&link_b, &[1; 16], Role::Joiner),
        ] {
            assert_ne!(joiner.ufrag, other.ufrag);
            assert_ne!(joiner.pass, other.pass);
        }
        assert_eq!(joiner, credentials(&link_a, &[1; 16], Role::Joiner));
        assert_eq!(format!("{:?}", reply()), "Reply(<redacted>)");
    }

    #[test]
    fn contact_needs_the_right_username_and_the_right_password() {
        let link = link(1);
        let local = reply().credentials(&link, Role::Joiner);
        let remote = reply().credentials(&link, Role::Minter);
        let names = (local.ufrag.as_str(), remote.ufrag.as_str());

        let valid = contact_request(names, &local.pass);
        assert!(is_authenticated_contact(&valid, &local, &remote));
        for forged in [
            contact_request(names, &remote.pass),
            contact_request((names.1, names.0), &local.pass),
            contact_request((names.0, "other"), &local.pass),
            valid[..valid.len() - 1].to_vec(),
            Vec::new(),
        ] {
            assert!(!is_authenticated_contact(&forged, &local, &remote));
        }
    }
}
