use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::channel::{ChannelConfig, ChannelId, Reliability};
use str0m::config::DtlsVersion;
use str0m::crypto::{Fingerprint, from_feature_flags};
use str0m::format::{Codec, FormatParams, PayloadParams};
use str0m::media::{Direction, Frequency, MediaKind, Mid, Pt};
use str0m::net::Protocol;
use str0m::{Candidate, CandidateKind, IceCreds, Rtc, RtcConfig, RtcError};

use super::peer_media::{FINGERPRINT_LEN, PeerMedia};

const ALLOWED_RTCP_FEEDBACK: &str = "a=rtcp-fb:111 transport-cc";
const MAX_CANDIDATES: usize = 16;

pub(super) fn control_channel_config() -> ChannelConfig {
    ChannelConfig {
        label: "resonance-control".to_owned(),
        ordered: true,
        reliability: Reliability::Reliable,
        negotiated: None,
        protocol: "resonance-control-v1".to_owned(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Mids([u8; Mids::LEN]);

impl Mids {
    const MID_LEN: usize = 3;
    pub(super) const LEN: usize = 2 * Self::MID_LEN;

    pub(super) fn from_bytes(bytes: [u8; Self::LEN]) -> Option<Self> {
        let mids = Self(bytes);
        (bytes.iter().all(u8::is_ascii_alphanumeric) && mids.audio() != mids.application())
            .then_some(mids)
    }

    pub(super) fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }

    fn audio(&self) -> &str {
        self.text(0)
    }

    fn application(&self) -> &str {
        self.text(Self::MID_LEN)
    }

    fn text(&self, start: usize) -> &str {
        std::str::from_utf8(&self.0[start..start + Self::MID_LEN]).expect("mids are ASCII")
    }
}

pub(super) fn rebuild_offer(media: &PeerMedia, credentials: &IceCreds, mids: &Mids) -> String {
    rebuild(media, credentials, mids, "actpass")
}

pub(super) fn rebuild_answer(media: &PeerMedia, credentials: &IceCreds, mids: &Mids) -> String {
    rebuild(media, credentials, mids, "passive")
}

fn rebuild(media: &PeerMedia, credentials: &IceCreds, mids: &Mids, setup: &str) -> String {
    let IceCreds { ufrag, pass } = credentials;
    let fingerprint = media
        .fingerprint()
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":");
    let transport = [
        format!("a=ice-ufrag:{ufrag}"),
        format!("a=ice-pwd:{pass}"),
        "a=ice-options:trickle".to_owned(),
        format!("a=fingerprint:sha-256 {fingerprint}"),
        format!("a=setup:{setup}"),
    ];
    let candidates = media.candidates().enumerate().map(|(index, address)| {
        // Codes exist because the private addresses could not be dialled, so ICE tries the public one first.
        let (kind, rank) = if index < media.hosts().len() {
            ("typ host", index as u32 + 1)
        } else {
            ("typ srflx raddr 0.0.0.0 rport 0", 0)
        };
        let priority = 126_u32 << 24 | (65_535 - rank) << 8 | 255;
        format!(
            "a=candidate:{index} 1 udp {priority} {} {} {kind} ufrag {ufrag}",
            address.ip(),
            address.port()
        )
    });
    let (audio, application) = (mids.audio(), mids.application());
    let mut lines = vec![
        "v=0".to_owned(),
        "o=- 1 1 IN IP4 0.0.0.0".to_owned(),
        "s=-".to_owned(),
        "t=0 0".to_owned(),
        format!("a=group:BUNDLE {audio} {application}"),
        "a=extmap-allow-mixed".to_owned(),
        "m=audio 9 UDP/TLS/RTP/SAVPF 111".to_owned(),
        "c=IN IP4 0.0.0.0".to_owned(),
    ];
    lines.extend(candidates);
    lines.extend(transport.iter().cloned());
    lines.extend([
        format!("a=mid:{audio}"),
        "a=extmap:1 urn:ietf:params:rtp-hdrext:ssrc-audio-level".to_owned(),
        "a=extmap:2 http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time".to_owned(),
        "a=extmap:3 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01"
            .to_owned(),
        "a=extmap:4 urn:ietf:params:rtp-hdrext:sdes:mid".to_owned(),
        "a=extmap:10 urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id".to_owned(),
        "a=extmap:11 urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id".to_owned(),
        "a=sendrecv".to_owned(),
        "a=rtcp-mux".to_owned(),
        "a=rtpmap:111 opus/48000/2".to_owned(),
        ALLOWED_RTCP_FEEDBACK.to_owned(),
        "a=fmtp:111 minptime=10;stereo=0;sprop-stereo=0;useinbandfec=0;usedtx=0".to_owned(),
        "m=application 9 UDP/DTLS/SCTP webrtc-datachannel".to_owned(),
        "c=IN IP4 0.0.0.0".to_owned(),
    ]);
    lines.extend(transport);
    lines.extend([
        format!("a=mid:{application}"),
        "a=sctp-port:5000".to_owned(),
        "a=max-message-size:262144".to_owned(),
    ]);
    format!("{}\r\n", lines.join("\r\n"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Error {
    Malformed,
    Unsupported,
}

pub(super) struct ValidatedOffer {
    sdp: SdpOffer,
    candidate_addresses: Vec<SocketAddr>,
}

impl ValidatedOffer {
    pub(super) fn parse(sdp: &str) -> Result<Self, Error> {
        let text = TextProfile::validate(sdp, SdpKind::Offer)?;
        let sdp = SdpOffer::from_sdp_string(sdp).map_err(|_| Error::Malformed)?;
        let profile = ParsedProfile::from_offer(&sdp)?;
        profile.validate(text.candidate_count)?;
        let candidate_addresses = profile.candidates.iter().map(Candidate::addr).collect();
        Ok(Self {
            sdp,
            candidate_addresses,
        })
    }

    pub(super) fn mids(&self) -> Option<Mids> {
        let mids: String = self
            .sdp
            .media_lines
            .iter()
            .map(|line| line.mid().to_string())
            .collect();
        Mids::from_bytes(mids.into_bytes().try_into().ok()?)
    }

    pub(super) fn audio_mid(&self) -> Mid {
        self.sdp.media_lines[0].mid()
    }

    pub(super) fn candidate_addresses(&self) -> &[SocketAddr] {
        &self.candidate_addresses
    }
}

pub(super) struct ValidatedAnswer {
    sdp: SdpAnswer,
    candidate_addresses: Vec<SocketAddr>,
    fingerprint: Vec<u8>,
}

impl ValidatedAnswer {
    pub(super) fn parse(sdp: &str) -> Result<Self, Error> {
        let text = TextProfile::validate(sdp, SdpKind::Answer)?;
        let sdp = SdpAnswer::from_sdp_string(sdp).map_err(|_| Error::Malformed)?;
        let profile = ParsedProfile::from_answer(&sdp)?;
        let fingerprint = profile.validate(text.candidate_count)?.bytes.clone();
        let candidate_addresses = profile.candidates.iter().map(Candidate::addr).collect();
        Ok(Self {
            sdp,
            candidate_addresses,
            fingerprint,
        })
    }

    pub(super) fn is_from(&self, fingerprint: &[u8; FINGERPRINT_LEN]) -> bool {
        self.fingerprint == fingerprint
    }

    pub(super) fn candidate_addresses(&self) -> &[SocketAddr] {
        &self.candidate_addresses
    }
}

pub(super) fn rtc_config() -> RtcConfig {
    let mut config = RtcConfig::new()
        .set_crypto_provider(Arc::new(from_feature_flags()))
        .set_dtls_version(DtlsVersion::Dtls12)
        .set_fingerprint_verification(true)
        .set_reordering_size_audio(0)
        .clear_codecs();
    config.codec_config().add_config(
        111.into(),
        None,
        Codec::Opus,
        Frequency::FORTY_EIGHT_KHZ,
        Some(2),
        FormatParams {
            min_p_time: Some(10),
            stereo: Some(false),
            sprop_stereo: Some(false),
            use_inband_fec: Some(false),
            use_dtx: Some(false),
            ..Default::default()
        },
    );
    config
}

pub(super) fn create_offer(rtc: &mut Rtc) -> (SdpOffer, SdpPendingOffer, ChannelId) {
    let mut changes = rtc.sdp_api();
    changes.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
    let channel_id = changes.add_channel_with_config(control_channel_config());
    let (offer, pending) = changes
        .apply()
        .expect("initial SDP changes require an offer");
    (offer, pending, channel_id)
}

pub(super) fn accept_offer(rtc: &mut Rtc, offer: ValidatedOffer) -> Result<SdpAnswer, RtcError> {
    rtc.sdp_api().accept_offer(offer.sdp)
}

pub(super) fn accept_answer(
    rtc: &mut Rtc,
    pending: SdpPendingOffer,
    answer: ValidatedAnswer,
) -> Result<(), RtcError> {
    rtc.sdp_api().accept_answer(pending, answer.sdp)
}

#[derive(Clone, Copy)]
enum SdpKind {
    Offer,
    Answer,
}

struct TextProfile {
    candidate_count: usize,
}

impl TextProfile {
    fn validate(sdp: &str, kind: SdpKind) -> Result<Self, Error> {
        let body = sdp.strip_suffix("\r\n").ok_or(Error::Malformed)?;
        if body.is_empty()
            || body.contains('\n') && body.split("\r\n").any(|line| line.contains('\n'))
        {
            return Err(Error::Malformed);
        }
        let lines = body.split("\r\n").collect::<Vec<_>>();
        if lines
            .iter()
            .any(|line| line.is_empty() || line.contains('\r'))
        {
            return Err(Error::Malformed);
        }

        let media_starts = lines
            .iter()
            .enumerate()
            .filter_map(|(index, line)| line.starts_with("m=").then_some(index))
            .collect::<Vec<_>>();
        if media_starts.len() != 2 {
            return Err(Error::Unsupported);
        }

        let session = &lines[..media_starts[0]];
        let audio = &lines[media_starts[0]..media_starts[1]];
        let application = &lines[media_starts[1]..];
        validate_direction(session, audio, application)?;
        validate_rtcp_mux(audio)?;
        validate_setup(&lines, kind)?;
        validate_ice_options(&lines)?;
        validate_feedback(session, audio, application)?;
        validate_data_channel(&lines, application)?;
        let candidate_count = validate_candidate_components(&lines)?;

        Ok(Self { candidate_count })
    }
}

fn validate_direction(session: &[&str], audio: &[&str], application: &[&str]) -> Result<(), Error> {
    let is_direction = |line: &&str| {
        matches!(
            *line,
            "a=sendrecv" | "a=sendonly" | "a=recvonly" | "a=inactive"
        )
    };
    if session.iter().chain(application).any(is_direction)
        || audio
            .iter()
            .copied()
            .filter(is_direction)
            .collect::<Vec<_>>()
            != ["a=sendrecv"]
    {
        return Err(Error::Unsupported);
    }
    Ok(())
}

fn validate_rtcp_mux(audio: &[&str]) -> Result<(), Error> {
    let lines = audio
        .iter()
        .copied()
        .filter(|line| line.starts_with("a=rtcp-mux"))
        .collect::<Vec<_>>();
    if lines != ["a=rtcp-mux"] {
        return Err(Error::Unsupported);
    }
    Ok(())
}

fn validate_setup(lines: &[&str], kind: SdpKind) -> Result<(), Error> {
    let setup = lines
        .iter()
        .copied()
        .filter(|line| line.starts_with("a=setup:"))
        .collect::<Vec<_>>();
    let Some(expected) = setup.first() else {
        return Err(Error::Unsupported);
    };
    if setup.iter().any(|line| {
        line != expected
            || match kind {
                SdpKind::Offer => *line != "a=setup:actpass",
                SdpKind::Answer => !matches!(*line, "a=setup:active" | "a=setup:passive"),
            }
    }) {
        return Err(Error::Unsupported);
    }
    Ok(())
}

fn validate_ice_options(lines: &[&str]) -> Result<(), Error> {
    if lines
        .iter()
        .any(|line| line.starts_with("a=ice-options:") && *line != "a=ice-options:trickle")
    {
        return Err(Error::Unsupported);
    }
    Ok(())
}

fn validate_feedback(session: &[&str], audio: &[&str], application: &[&str]) -> Result<(), Error> {
    if session
        .iter()
        .chain(application)
        .any(|line| line.starts_with("a=rtcp-fb:"))
    {
        return Err(Error::Unsupported);
    }
    let feedback = audio
        .iter()
        .copied()
        .filter(|line| line.starts_with("a=rtcp-fb:"))
        .collect::<Vec<_>>();
    if feedback.len() > 1
        || feedback
            .first()
            .is_some_and(|line| *line != ALLOWED_RTCP_FEEDBACK)
    {
        return Err(Error::Unsupported);
    }
    Ok(())
}

fn validate_data_channel(lines: &[&str], application: &[&str]) -> Result<(), Error> {
    let fields = application
        .first()
        .ok_or(Error::Unsupported)?
        .split_ascii_whitespace()
        .collect::<Vec<_>>();
    if fields.len() != 4
        || fields[0] != "m=application"
        || fields[1].parse::<u16>().ok().is_none_or(|port| port == 0)
        || fields[2] != "UDP/DTLS/SCTP"
        || fields[3] != "webrtc-datachannel"
    {
        return Err(Error::Unsupported);
    }

    let sctp_ports = lines
        .iter()
        .copied()
        .filter(|line| line.starts_with("a=sctp-port:"))
        .collect::<Vec<_>>();
    let max_message_sizes = lines
        .iter()
        .copied()
        .filter(|line| line.starts_with("a=max-message-size:"))
        .collect::<Vec<_>>();
    if sctp_ports != ["a=sctp-port:5000"]
        || !application.contains(&"a=sctp-port:5000")
        || max_message_sizes.len() != 1
        || !application.contains(&max_message_sizes[0])
        || max_message_sizes[0]
            .strip_prefix("a=max-message-size:")
            .and_then(|value| value.parse::<usize>().ok())
            .is_none_or(|size| size == 0)
        || lines.iter().any(|line| line.starts_with("a=sctp-init:"))
    {
        return Err(Error::Unsupported);
    }
    Ok(())
}

fn validate_candidate_components(lines: &[&str]) -> Result<usize, Error> {
    let candidates = lines
        .iter()
        .filter(|line| line.starts_with("a=candidate:"))
        .collect::<Vec<_>>();
    if candidates.iter().any(|line| {
        line.split_ascii_whitespace()
            .nth(1)
            .and_then(|component| component.parse::<u16>().ok())
            != Some(1)
    }) {
        return Err(Error::Unsupported);
    }
    Ok(candidates.len())
}

fn validate_candidate_fields(candidate: &Candidate) -> Result<(), Error> {
    if !matches!(
        candidate.kind(),
        CandidateKind::Host | CandidateKind::ServerReflexive
    ) || candidate.proto() != Protocol::Udp
    {
        return Err(Error::Unsupported);
    }
    let IpAddr::V4(ip) = candidate.addr().ip() else {
        return Err(Error::Unsupported);
    };
    if candidate.addr().port() == 0 || !usable_ipv4(ip) {
        return Err(Error::Unsupported);
    }
    Ok(())
}

fn usable_ipv4(ip: Ipv4Addr) -> bool {
    !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast() && !ip.is_link_local()
}

struct ParsedProfile {
    audio_type: String,
    audio_proto: String,
    audio_disabled: bool,
    audio_direction: Direction,
    audio_pts: Vec<Pt>,
    audio_params: Vec<PayloadParams>,
    application_type: String,
    application_proto: String,
    application_disabled: bool,
    application_pts: Vec<Pt>,
    session_setup: Option<String>,
    audio_setup: Option<String>,
    application_setup: Option<String>,
    session_fingerprint: Option<Fingerprint>,
    audio_fingerprint: Option<Fingerprint>,
    application_fingerprint: Option<Fingerprint>,
    session_ice: Option<IceCreds>,
    audio_ice: Option<IceCreds>,
    application_ice: Option<IceCreds>,
    candidates: Vec<Candidate>,
    audio_mid: String,
    application_mid: String,
    max_message_size: Option<usize>,
    sctp_init: Option<String>,
}

impl ParsedProfile {
    fn from_offer(sdp: &SdpOffer) -> Result<Self, Error> {
        if sdp.media_lines.len() != 2 {
            return Err(Error::Unsupported);
        }
        let audio = &sdp.media_lines[0];
        let application = &sdp.media_lines[1];
        Ok(Self {
            audio_type: audio.typ.to_string(),
            audio_proto: audio.proto.proto_line().to_owned(),
            audio_disabled: audio.disabled,
            audio_direction: audio.direction(),
            audio_pts: audio.pts.clone(),
            audio_params: audio.rtp_params(),
            application_type: application.typ.to_string(),
            application_proto: application.proto.proto_line().to_owned(),
            application_disabled: application.disabled,
            application_pts: application.pts.clone(),
            session_setup: sdp
                .session
                .setup()
                .map(|setup| setup.setup_line().to_owned()),
            audio_setup: audio.setup().map(|setup| setup.setup_line().to_owned()),
            application_setup: application
                .setup()
                .map(|setup| setup.setup_line().to_owned()),
            session_fingerprint: sdp.session.fingerprint(),
            audio_fingerprint: audio.fingerprint(),
            application_fingerprint: application.fingerprint(),
            session_ice: sdp.session.ice_creds(),
            audio_ice: audio.ice_creds(),
            application_ice: application.ice_creds(),
            candidates: sdp
                .session
                .ice_candidates()
                .chain(audio.ice_candidates())
                .chain(application.ice_candidates())
                .cloned()
                .collect(),
            audio_mid: audio.mid().to_string(),
            application_mid: application.mid().to_string(),
            max_message_size: application.max_message_size(),
            sctp_init: application.sctp_init().map(str::to_owned),
        })
    }

    fn from_answer(sdp: &SdpAnswer) -> Result<Self, Error> {
        if sdp.media_lines.len() != 2 {
            return Err(Error::Unsupported);
        }
        let audio = &sdp.media_lines[0];
        let application = &sdp.media_lines[1];
        Ok(Self {
            audio_type: audio.typ.to_string(),
            audio_proto: audio.proto.proto_line().to_owned(),
            audio_disabled: audio.disabled,
            audio_direction: audio.direction(),
            audio_pts: audio.pts.clone(),
            audio_params: audio.rtp_params(),
            application_type: application.typ.to_string(),
            application_proto: application.proto.proto_line().to_owned(),
            application_disabled: application.disabled,
            application_pts: application.pts.clone(),
            session_setup: sdp
                .session
                .setup()
                .map(|setup| setup.setup_line().to_owned()),
            audio_setup: audio.setup().map(|setup| setup.setup_line().to_owned()),
            application_setup: application
                .setup()
                .map(|setup| setup.setup_line().to_owned()),
            session_fingerprint: sdp.session.fingerprint(),
            audio_fingerprint: audio.fingerprint(),
            application_fingerprint: application.fingerprint(),
            session_ice: sdp.session.ice_creds(),
            audio_ice: audio.ice_creds(),
            application_ice: application.ice_creds(),
            candidates: sdp
                .session
                .ice_candidates()
                .chain(audio.ice_candidates())
                .chain(application.ice_candidates())
                .cloned()
                .collect(),
            audio_mid: audio.mid().to_string(),
            application_mid: application.mid().to_string(),
            max_message_size: application.max_message_size(),
            sctp_init: application.sctp_init().map(str::to_owned),
        })
    }

    fn validate(&self, candidate_count: usize) -> Result<&Fingerprint, Error> {
        if self.audio_type != "audio"
            || self.audio_proto != "UDP/TLS/RTP/SAVPF"
            || self.audio_disabled
            || self.audio_direction != Direction::SendRecv
            || self.audio_pts != [Pt::from(111)]
            || self.application_type != "application"
            || self.application_proto != "UDP/DTLS/SCTP"
            || self.application_disabled
            || !self.application_pts.is_empty()
            || self.audio_mid == self.application_mid
            || self.max_message_size.is_none_or(|size| size == 0)
            || self.sctp_init.is_some()
        {
            return Err(Error::Unsupported);
        }
        self.validate_codec()?;
        let (ice, fingerprint) = self.validate_transport()?;
        self.validate_candidates(candidate_count, ice)?;
        Ok(fingerprint)
    }

    fn validate_codec(&self) -> Result<(), Error> {
        if self.audio_params.len() != 1 {
            return Err(Error::Unsupported);
        }
        let opus = &self.audio_params[0];
        if opus.pt() != 111.into()
            || opus.resend().is_some()
            || opus.spec().codec != Codec::Opus
            || opus.spec().clock_rate != Frequency::FORTY_EIGHT_KHZ
            || opus.spec().channels != Some(2)
            || opus.spec().format
                != (FormatParams {
                    min_p_time: Some(10),
                    stereo: Some(false),
                    sprop_stereo: Some(false),
                    use_inband_fec: Some(false),
                    use_dtx: Some(false),
                    ..Default::default()
                })
            || opus.fb_nack()
            || opus.fb_pli()
            || opus.fb_fir()
            || opus.fb_remb()
        {
            return Err(Error::Unsupported);
        }
        Ok(())
    }

    fn validate_transport(&self) -> Result<(&IceCreds, &Fingerprint), Error> {
        shared_value(
            self.session_setup.as_ref(),
            self.audio_setup.as_ref(),
            self.application_setup.as_ref(),
        )?;
        let fingerprint = shared_value(
            self.session_fingerprint.as_ref(),
            self.audio_fingerprint.as_ref(),
            self.application_fingerprint.as_ref(),
        )?;
        if fingerprint.hash_func != "sha-256" || fingerprint.bytes.len() != 32 {
            return Err(Error::Unsupported);
        }
        let ice = shared_value(
            self.session_ice.as_ref(),
            self.audio_ice.as_ref(),
            self.application_ice.as_ref(),
        )?;
        if ice.ufrag.is_empty() || ice.pass.is_empty() {
            return Err(Error::Unsupported);
        }
        Ok((ice, fingerprint))
    }

    fn validate_candidates(&self, candidate_count: usize, ice: &IceCreds) -> Result<(), Error> {
        if self.candidates.len() != candidate_count
            || !(1..=MAX_CANDIDATES).contains(&self.candidates.len())
        {
            return Err(Error::Unsupported);
        }
        let mut addresses = HashSet::new();
        for candidate in &self.candidates {
            validate_candidate_fields(candidate)?;
            if candidate.ufrag() != Some(ice.ufrag.as_str()) || !addresses.insert(candidate.addr())
            {
                return Err(Error::Unsupported);
            }
        }
        Ok(())
    }
}

fn shared_value<'a, T: Eq>(
    session: Option<&'a T>,
    audio: Option<&'a T>,
    application: Option<&'a T>,
) -> Result<&'a T, Error> {
    if session.is_none() && (audio.is_none() || application.is_none()) {
        return Err(Error::Unsupported);
    }
    let shared = session
        .or(audio)
        .or(application)
        .ok_or(Error::Unsupported)?;
    if [session, audio, application]
        .into_iter()
        .flatten()
        .any(|value| value != shared)
    {
        return Err(Error::Unsupported);
    }
    Ok(shared)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::net::SocketAddr;
    use std::sync::OnceLock;
    use std::time::Instant;

    use str0m::Candidate;
    use str0m::config::DtlsVersion;
    use str0m::format::{Codec, FormatParams};
    use str0m::media::Frequency;

    use super::*;

    const HOST_CANDIDATE: &str = "a=candidate:test 1 udp 2130706431 127.0.0.1 5000 typ host";

    #[derive(Clone, Copy)]
    enum Kind {
        Offer,
        Answer,
    }

    fn approved_sdps() -> &'static (String, String) {
        static SDPS: OnceLock<(String, String)> = OnceLock::new();
        SDPS.get_or_init(|| {
            let now = Instant::now();
            let mut offerer = rtc_config().build(now);
            offerer.add_local_candidate(
                Candidate::host("127.0.0.1:5000".parse::<SocketAddr>().unwrap(), "udp").unwrap(),
            );
            let (offer, pending, _) = create_offer(&mut offerer);
            let offer_sdp = offer.to_sdp_string();

            let mut answerer = rtc_config().build(now);
            answerer.add_local_candidate(
                Candidate::host("127.0.0.1:5001".parse::<SocketAddr>().unwrap(), "udp").unwrap(),
            );
            let answer = accept_offer(
                &mut answerer,
                ValidatedOffer::parse(&offer_sdp).unwrap_or_else(|error| {
                    panic!("generated offer must validate: {error:?}\n{offer_sdp}")
                }),
            )
            .unwrap();
            let answer_sdp = answer.to_sdp_string();
            accept_answer(
                &mut offerer,
                pending,
                ValidatedAnswer::parse(&answer_sdp).unwrap_or_else(|error| {
                    panic!("generated answer must validate: {error:?}\n{answer_sdp}")
                }),
            )
            .unwrap();

            (offer_sdp, answer_sdp)
        })
    }

    fn rewrite(sdp: &str, change: impl FnOnce(&mut Vec<String>)) -> String {
        let mut lines = sdp.lines().map(str::to_owned).collect::<Vec<_>>();
        change(&mut lines);
        format!("{}\r\n", lines.join("\r\n"))
    }

    fn replace_unique_line(sdp: &str, old: &str, new: &str) -> String {
        rewrite(sdp, |lines| {
            let matches = lines.iter_mut().filter(|line| line.as_str() == old);
            assert_eq!(matches.count(), 1, "fixture line must be unique: {old}");
            *lines.iter_mut().find(|line| line.as_str() == old).unwrap() = new.to_owned();
        })
    }

    fn candidate_line(sdp: &str) -> &str {
        let mut candidates = sdp.lines().filter(|line| line.starts_with("a=candidate:"));
        let candidate = candidates.next().expect("fixture needs a candidate");
        assert!(candidates.next().is_none());
        candidate
    }

    fn assert_rejected_before_application(kind: Kind, sdp: &str) {
        let applied = Cell::new(false);
        let result = match kind {
            Kind::Offer => ValidatedOffer::parse(sdp).map(|_| applied.set(true)),
            Kind::Answer => ValidatedAnswer::parse(sdp).map(|_| applied.set(true)),
        };
        assert!(result.is_err());
        assert!(!applied.get());
    }

    fn assert_offer_and_answer_rejected(mutator: impl Fn(&str) -> String) {
        let (offer, answer) = approved_sdps();
        assert_rejected_before_application(Kind::Offer, &mutator(offer));
        assert_rejected_before_application(Kind::Answer, &mutator(answer));
    }

    #[test]
    fn rtc_configuration_pins_crypto_reordering_and_opus() {
        let mut config = rtc_config();
        assert_eq!(config.dtls_version(), DtlsVersion::Dtls12);
        assert!(config.fingerprint_verification());
        assert_eq!(config.reordering_size_audio(), 0);

        let codecs = config.codec_config().params();
        assert_eq!(codecs.len(), 1);
        let opus = &codecs[0];
        assert_eq!(opus.pt(), 111.into());
        assert_eq!(opus.resend(), None);
        assert_eq!(opus.spec().codec, Codec::Opus);
        assert_eq!(opus.spec().clock_rate, Frequency::FORTY_EIGHT_KHZ);
        assert_eq!(opus.spec().channels, Some(2));
        assert_eq!(
            opus.spec().format,
            FormatParams {
                min_p_time: Some(10),
                stereo: Some(false),
                sprop_stereo: Some(false),
                use_inband_fec: Some(false),
                use_dtx: Some(false),
                ..Default::default()
            }
        );
        assert!(opus.fb_transport_cc());
        assert!(!opus.fb_nack());
        assert!(!opus.fb_pli());
        assert!(!opus.fb_fir());
        assert!(!opus.fb_remb());
    }

    #[test]
    fn generated_offer_and_answer_have_only_approved_media_shape() {
        let (offer, answer) = approved_sdps();
        for (kind, sdp) in [(Kind::Offer, offer), (Kind::Answer, answer)] {
            let media = sdp
                .lines()
                .filter(|line| line.starts_with("m="))
                .collect::<Vec<_>>();
            assert_eq!(
                media,
                [
                    "m=audio 9 UDP/TLS/RTP/SAVPF 111",
                    "m=application 9 UDP/DTLS/SCTP webrtc-datachannel"
                ]
            );
            assert_eq!(
                sdp.lines()
                    .filter(|line| line.starts_with("a=rtpmap:"))
                    .collect::<Vec<_>>(),
                ["a=rtpmap:111 opus/48000/2"]
            );
            assert_eq!(
                sdp.lines()
                    .filter(|line| line.starts_with("a=fmtp:"))
                    .collect::<Vec<_>>(),
                ["a=fmtp:111 minptime=10;stereo=0;sprop-stereo=0;useinbandfec=0;usedtx=0"]
            );
            assert_eq!(
                sdp.lines()
                    .filter(|line| line.starts_with("a=rtcp-fb:"))
                    .collect::<Vec<_>>(),
                ["a=rtcp-fb:111 transport-cc"]
            );
            match kind {
                Kind::Offer => assert!(ValidatedOffer::parse(sdp).is_ok()),
                Kind::Answer => assert!(ValidatedAnswer::parse(sdp).is_ok()),
            }
        }
    }

    #[test]
    fn validated_sdp_exposes_addresses_from_parsed_candidates() {
        let (offer, answer) = approved_sdps();

        assert_eq!(
            ValidatedOffer::parse(offer).unwrap().candidate_addresses(),
            ["127.0.0.1:5000".parse::<SocketAddr>().unwrap()]
        );
        assert_eq!(
            ValidatedAnswer::parse(answer)
                .unwrap()
                .candidate_addresses(),
            ["127.0.0.1:5001".parse::<SocketAddr>().unwrap()]
        );
    }

    #[test]
    fn origin_identity_and_versions_do_not_define_profile() {
        let (offer, answer) = approved_sdps();
        for (kind, sdp) in [(Kind::Offer, offer), (Kind::Answer, answer)] {
            let changed = rewrite(sdp, |lines| {
                let origin = lines
                    .iter_mut()
                    .find(|line| line.starts_with("o="))
                    .unwrap();
                let mut fields = origin.split_ascii_whitespace().collect::<Vec<_>>();
                fields[0] = "o=peer";
                fields[1] = "42";
                fields[2] = "99";
                *origin = fields.join(" ");
            });
            match kind {
                Kind::Offer => assert!(ValidatedOffer::parse(&changed).is_ok()),
                Kind::Answer => assert!(ValidatedAnswer::parse(&changed).is_ok()),
            }
        }
    }

    #[test]
    fn extra_codec_is_rejected_before_application() {
        assert_offer_and_answer_rejected(|sdp| {
            rewrite(sdp, |lines| {
                let m = lines
                    .iter_mut()
                    .find(|line| line.starts_with("m=audio "))
                    .unwrap();
                m.push_str(" 0");
                let rtpmap = lines
                    .iter()
                    .position(|line| line == "a=rtpmap:111 opus/48000/2")
                    .unwrap();
                lines.insert(rtpmap + 1, "a=rtpmap:0 PCMU/8000".to_owned());
            })
        });
    }

    #[test]
    fn extra_media_is_rejected_before_application() {
        assert_offer_and_answer_rejected(|sdp| {
            rewrite(sdp, |lines| {
                let audio = lines
                    .iter()
                    .position(|line| line.starts_with("m=audio "))
                    .unwrap();
                let application = lines
                    .iter()
                    .position(|line| line.starts_with("m=application "))
                    .unwrap();
                let mut extra = lines[audio..application].to_vec();
                extra[0] = extra[0].replacen("m=audio", "m=video", 1);
                lines.splice(application..application, extra);
            })
        });
    }

    #[test]
    fn parsed_media_attribute_order_does_not_define_profile() {
        let (offer, answer) = approved_sdps();
        for (kind, sdp) in [(Kind::Offer, offer), (Kind::Answer, answer)] {
            let changed = rewrite(sdp, |lines| {
                let audio = lines
                    .iter()
                    .position(|line| line.starts_with("m=audio "))
                    .unwrap();
                let application = lines
                    .iter()
                    .position(|line| line.starts_with("m=application "))
                    .unwrap();
                lines[audio + 2..application].reverse();
                lines[application + 2..].reverse();
            });
            match kind {
                Kind::Offer => assert!(ValidatedOffer::parse(&changed).is_ok()),
                Kind::Answer => assert!(ValidatedAnswer::parse(&changed).is_ok()),
            }
        }
    }

    #[test]
    fn header_extension_list_does_not_define_profile() {
        let (offer, answer) = approved_sdps();
        for (kind, sdp) in [(Kind::Offer, offer), (Kind::Answer, answer)] {
            let changed = rewrite(sdp, |lines| {
                lines.retain(|line| !line.starts_with("a=extmap:"));
            });
            match kind {
                Kind::Offer => assert!(ValidatedOffer::parse(&changed).is_ok()),
                Kind::Answer => assert!(ValidatedAnswer::parse(&changed).is_ok()),
            }
        }
    }

    #[test]
    fn ssrc_attribute_order_does_not_define_profile() {
        let (offer, answer) = approved_sdps();
        for (kind, sdp) in [(Kind::Offer, offer), (Kind::Answer, answer)] {
            let changed = rewrite(sdp, |lines| {
                let positions = lines
                    .iter()
                    .enumerate()
                    .filter_map(|(index, line)| line.starts_with("a=ssrc:").then_some(index))
                    .collect::<Vec<_>>();
                assert_eq!(positions.len(), 2);
                lines.swap(positions[0], positions[1]);
            });
            match kind {
                Kind::Offer => assert!(ValidatedOffer::parse(&changed).is_ok()),
                Kind::Answer => assert!(ValidatedAnswer::parse(&changed).is_ok()),
            }
        }
    }

    #[test]
    fn wrong_audio_direction_is_rejected_before_application() {
        assert_offer_and_answer_rejected(|sdp| {
            replace_unique_line(sdp, "a=sendrecv", "a=sendonly")
        });
    }

    #[test]
    fn direction_outside_audio_is_rejected_before_application() {
        assert_offer_and_answer_rejected(|sdp| {
            rewrite(sdp, |lines| {
                let first_media = lines
                    .iter()
                    .position(|line| line.starts_with("m="))
                    .unwrap();
                lines.insert(first_media, "a=sendrecv".to_owned());
            })
        });
        assert_offer_and_answer_rejected(|sdp| {
            rewrite(sdp, |lines| {
                let application = lines
                    .iter()
                    .position(|line| line.starts_with("m=application "))
                    .unwrap();
                lines.insert(application + 1, "a=sendrecv".to_owned());
            })
        });
    }

    #[test]
    fn duplicate_or_alternate_audio_direction_is_rejected_before_application() {
        for direction in ["a=sendrecv", "a=sendonly", "a=recvonly", "a=inactive"] {
            assert_offer_and_answer_rejected(|sdp| {
                rewrite(sdp, |lines| {
                    let sendrecv = lines.iter().position(|line| line == "a=sendrecv").unwrap();
                    lines.insert(sendrecv + 1, direction.to_owned());
                })
            });
        }
    }

    #[test]
    fn disallowed_feedback_is_rejected_before_application() {
        for feedback in ["nack", "nack pli", "ccm fir", "goog-remb"] {
            assert_offer_and_answer_rejected(|sdp| {
                replace_unique_line(
                    sdp,
                    "a=rtcp-fb:111 transport-cc",
                    &format!("a=rtcp-fb:111 {feedback}"),
                )
            });
        }
    }

    #[test]
    fn candidate_attribute_position_does_not_define_profile() {
        let (offer, answer) = approved_sdps();
        for (kind, sdp) in [(Kind::Offer, offer), (Kind::Answer, answer)] {
            let changed = rewrite(sdp, |lines| {
                let candidate = lines
                    .iter()
                    .position(|line| line.starts_with("a=candidate:"))
                    .map(|position| lines.remove(position))
                    .unwrap();
                let application = lines
                    .iter()
                    .position(|line| line.starts_with("m=application "))
                    .unwrap();
                lines.insert(application, candidate);
            });
            match kind {
                Kind::Offer => assert!(ValidatedOffer::parse(&changed).is_ok()),
                Kind::Answer => assert!(ValidatedAnswer::parse(&changed).is_ok()),
            }
        }
    }

    #[test]
    fn parsed_candidate_extensions_do_not_define_profile() {
        let (offer, answer) = approved_sdps();
        for (kind, sdp) in [(Kind::Offer, offer), (Kind::Answer, answer)] {
            let candidate = candidate_line(sdp);
            let extended = candidate.replacen(" ufrag ", " generation 0 network-id 1 ufrag ", 1);
            assert_ne!(extended, candidate);
            let changed = replace_unique_line(sdp, candidate, &extended);
            match kind {
                Kind::Offer => assert!(ValidatedOffer::parse(&changed).is_ok()),
                Kind::Answer => assert!(ValidatedAnswer::parse(&changed).is_ok()),
            }
        }
    }

    #[test]
    fn malformed_candidate_is_rejected_before_application() {
        assert_offer_and_answer_rejected(|sdp| {
            let candidate = candidate_line(sdp).to_owned();
            replace_unique_line(sdp, &candidate, "a=candidate:broken")
        });
    }

    #[test]
    fn non_rtp_candidate_component_is_rejected_before_application() {
        assert_offer_and_answer_rejected(|sdp| {
            let candidate = candidate_line(sdp).to_owned();
            let mut fields = candidate.split_ascii_whitespace().collect::<Vec<_>>();
            fields[1] = "2";
            replace_unique_line(sdp, &candidate, &fields.join(" "))
        });
    }

    #[test]
    fn missing_candidates_are_rejected_before_application() {
        assert_offer_and_answer_rejected(|sdp| {
            rewrite(sdp, |lines| {
                lines.retain(|line| !line.starts_with("a=candidate:"));
            })
        });
    }

    #[test]
    fn duplicate_candidates_are_rejected_before_application() {
        assert_offer_and_answer_rejected(|sdp| {
            let candidate = candidate_line(sdp).to_owned();
            rewrite(sdp, |lines| {
                let position = lines.iter().position(|line| line == &candidate).unwrap();
                lines.insert(position, candidate);
            })
        });
    }

    #[test]
    fn candidate_ufrag_must_match_media_ice_credentials() {
        assert_offer_and_answer_rejected(|sdp| {
            let candidate = candidate_line(sdp).to_owned();
            let mut fields = candidate.split_ascii_whitespace().collect::<Vec<_>>();
            let ufrag = fields.iter().position(|field| *field == "ufrag").unwrap();
            fields[ufrag + 1] = "mismatched";
            replace_unique_line(sdp, &candidate, &fields.join(" "))
        });
    }

    #[test]
    fn more_than_sixteen_candidates_is_rejected_before_application() {
        assert_offer_and_answer_rejected(|sdp| {
            let candidate = candidate_line(sdp).to_owned();
            rewrite(sdp, |lines| {
                let position = lines.iter().position(|line| line == &candidate).unwrap();
                let ufrag = candidate.split_ascii_whitespace().nth(9).unwrap();
                let candidates = (0..17)
                    .map(|index| {
                        format!(
                            "a=candidate:test{index} 1 udp 2130706431 127.0.0.1 {} typ host ufrag {ufrag}",
                            5000 + index
                        )
                    })
                    .collect::<Vec<_>>();
                lines.splice(position..=position, candidates);
            })
        });
    }

    #[test]
    fn disallowed_candidate_classes_are_rejected_before_application() {
        let substitutions = [
            (4, "::1"),
            (7, "relay"),
            (7, "prflx"),
            (2, "tcp"),
            (4, "0.0.0.0"),
            (4, "239.1.2.3"),
            (4, "255.255.255.255"),
            (4, "169.254.1.2"),
            (5, "0"),
        ];
        for (field, value) in substitutions {
            assert_offer_and_answer_rejected(|sdp| {
                let candidate = candidate_line(sdp).to_owned();
                let mut fields = candidate.split_ascii_whitespace().collect::<Vec<_>>();
                fields[field] = value;
                replace_unique_line(sdp, &candidate, &fields.join(" "))
            });
        }
    }

    #[test]
    fn missing_fingerprint_is_rejected_before_application() {
        assert_offer_and_answer_rejected(|sdp| {
            rewrite(sdp, |lines| {
                lines.retain(|line| !line.starts_with("a=fingerprint:"));
            })
        });
    }

    #[test]
    fn changed_fingerprint_is_rejected_before_application() {
        assert_offer_and_answer_rejected(|sdp| {
            rewrite(sdp, |lines| {
                let positions = lines
                    .iter()
                    .enumerate()
                    .filter_map(|(index, line)| line.starts_with("a=fingerprint:").then_some(index))
                    .collect::<Vec<_>>();
                assert_eq!(positions.len(), 2);
                let fingerprint = lines[positions[1]]
                    .strip_prefix("a=fingerprint:sha-256 ")
                    .unwrap();
                let (first, rest) = fingerprint.split_once(':').unwrap();
                let first = if first == "00" { "01" } else { "00" };
                lines[positions[1]] = format!("a=fingerprint:sha-256 {first}:{rest}");
            })
        });
    }

    #[test]
    fn missing_rtcp_mux_is_rejected_before_application() {
        assert_offer_and_answer_rejected(|sdp| {
            rewrite(sdp, |lines| lines.retain(|line| line != "a=rtcp-mux"))
        });
    }

    #[test]
    fn substituted_opus_profile_fields_are_rejected_before_application() {
        let substitutions = [
            (
                "m=audio 9 UDP/TLS/RTP/SAVPF 111",
                "m=audio 9 UDP/TLS/RTP/SAVPF 112",
            ),
            ("a=rtpmap:111 opus/48000/2", "a=rtpmap:111 PCMU/48000/2"),
            ("a=rtpmap:111 opus/48000/2", "a=rtpmap:111 opus/16000/2"),
            ("a=rtpmap:111 opus/48000/2", "a=rtpmap:111 opus/48000/1"),
            (
                "a=fmtp:111 minptime=10;stereo=0;sprop-stereo=0;useinbandfec=0;usedtx=0",
                "a=fmtp:111 minptime=20;stereo=0;sprop-stereo=0;useinbandfec=0;usedtx=0",
            ),
            (
                "a=fmtp:111 minptime=10;stereo=0;sprop-stereo=0;useinbandfec=0;usedtx=0",
                "a=fmtp:111 minptime=10;stereo=1;sprop-stereo=0;useinbandfec=0;usedtx=0",
            ),
            (
                "a=fmtp:111 minptime=10;stereo=0;sprop-stereo=0;useinbandfec=0;usedtx=0",
                "a=fmtp:111 minptime=10;stereo=0;sprop-stereo=1;useinbandfec=0;usedtx=0",
            ),
            (
                "a=fmtp:111 minptime=10;stereo=0;sprop-stereo=0;useinbandfec=0;usedtx=0",
                "a=fmtp:111 minptime=10;stereo=0;sprop-stereo=0;useinbandfec=1;usedtx=0",
            ),
            (
                "a=fmtp:111 minptime=10;stereo=0;sprop-stereo=0;useinbandfec=0;usedtx=0",
                "a=fmtp:111 minptime=10;stereo=0;sprop-stereo=0;useinbandfec=0;usedtx=1",
            ),
        ];
        for (old, new) in substitutions {
            assert_offer_and_answer_rejected(|sdp| replace_unique_line(sdp, old, new));
        }
    }

    #[test]
    fn substituted_data_channel_fields_are_rejected_before_application() {
        let substitutions = [
            (
                "m=application 9 UDP/DTLS/SCTP webrtc-datachannel",
                "m=application 9 DTLS/SCTP webrtc-datachannel",
            ),
            (
                "m=application 9 UDP/DTLS/SCTP webrtc-datachannel",
                "m=application 9 UDP/DTLS/SCTP 5000",
            ),
            ("a=sctp-port:5000", "a=sctp-port:5001"),
        ];
        for (old, new) in substitutions {
            assert_offer_and_answer_rejected(|sdp| replace_unique_line(sdp, old, new));
        }
    }

    #[test]
    fn substituted_transport_identity_fields_are_rejected_before_application() {
        assert_offer_and_answer_rejected(|sdp| {
            rewrite(sdp, |lines| {
                let positions = lines
                    .iter()
                    .enumerate()
                    .filter_map(|(index, line)| line.starts_with("a=ice-ufrag:").then_some(index))
                    .collect::<Vec<_>>();
                assert_eq!(positions.len(), 2);
                lines[positions[1]] = "a=ice-ufrag:substituted".to_owned();
            })
        });
        assert_offer_and_answer_rejected(|sdp| {
            rewrite(sdp, |lines| {
                for line in lines
                    .iter_mut()
                    .filter(|line| line.starts_with("a=fingerprint:sha-256"))
                {
                    *line = "a=fingerprint:sha-384 00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00".to_owned();
                }
            })
        });
    }

    #[test]
    fn offer_and_answer_setup_roles_are_pinned() {
        let (offer, answer) = approved_sdps();
        let bad_offer = rewrite(offer, |lines| {
            for line in lines
                .iter_mut()
                .filter(|line| line.as_str() == "a=setup:actpass")
            {
                *line = "a=setup:active".to_owned();
            }
        });
        assert_rejected_before_application(Kind::Offer, &bad_offer);

        let setup = answer
            .lines()
            .find(|line| line.starts_with("a=setup:"))
            .unwrap();
        let bad_answer = rewrite(answer, |lines| {
            for line in lines.iter_mut().filter(|line| line.as_str() == setup) {
                *line = "a=setup:actpass".to_owned();
            }
        });
        assert_rejected_before_application(Kind::Answer, &bad_answer);
    }

    #[test]
    fn approved_host_candidate_fixture_is_well_formed() {
        assert_eq!(
            Candidate::from_sdp_string(HOST_CANDIDATE.strip_prefix("a=").unwrap())
                .unwrap()
                .addr(),
            "127.0.0.1:5000".parse::<SocketAddr>().unwrap()
        );
    }

    fn comparable(sdp: &str) -> Vec<&str> {
        let varies = ["o=", "a=candidate:", "a=ssrc:", "a=msid"];
        let mut lines: Vec<_> = sdp
            .lines()
            .filter(|line| !varies.iter().any(|prefix| line.starts_with(prefix)))
            .collect();
        lines.sort_unstable();
        lines
    }

    #[test]
    fn rebuilt_sdp_matches_what_str0m_generates() {
        let identity = crate::net::direct::identity::Identity::generate().unwrap();
        let credentials = IceCreds {
            ufrag: "0011223344556677".to_owned(),
            pass: "00112233445566778899aabbccddeeff".to_owned(),
        };
        let address = "192.168.1.2:5000".parse().unwrap();
        let build = || {
            let mut rtc = rtc_config()
                .set_dtls_cert(identity.certificate())
                .set_local_ice_credentials(credentials.clone())
                .build(Instant::now());
            rtc.add_local_candidate(Candidate::host(address, "udp").unwrap());
            rtc
        };
        let SocketAddr::V4(host) = address else {
            panic!("IPv4 expected")
        };
        let media = PeerMedia::new(vec![host], None, identity.fingerprint()).unwrap();

        let offer = create_offer(&mut build()).0.to_sdp_string();
        let validated = ValidatedOffer::parse(&offer).unwrap();
        let mids = validated.mids().unwrap();
        let answer = accept_offer(&mut build(), validated)
            .unwrap()
            .to_sdp_string();

        assert_eq!(
            comparable(&rebuild_offer(&media, &credentials, &mids)),
            comparable(&offer)
        );
        assert_eq!(
            comparable(&rebuild_answer(&media, &credentials, &mids)),
            comparable(&answer)
        );
    }
}
