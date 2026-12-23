use sha2::{Digest as _, Sha256};
use str0m::config::DtlsCert;
use str0m::crypto::from_feature_flags;

use super::peer_media::FINGERPRINT_LEN;

#[derive(Clone)]
pub(super) struct Identity {
    certificate: DtlsCert,
    fingerprint: [u8; FINGERPRINT_LEN],
}

impl Identity {
    pub(super) fn generate() -> Option<Self> {
        let certificate = from_feature_flags().dtls_provider.generate_certificate()?;
        let fingerprint = Sha256::digest(&certificate.certificate).into();
        Some(Self {
            certificate,
            fingerprint,
        })
    }

    pub(super) fn certificate(&self) -> DtlsCert {
        self.certificate.clone()
    }

    pub(super) fn fingerprint(&self) -> [u8; FINGERPRINT_LEN] {
        self.fingerprint
    }
}
