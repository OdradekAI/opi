//! Packaged Node v22.19.0 default roots (RDF-23).
//!
//! The PEM file is the unmodified output of `scripts/extract-node-root-store.py`
//! for that runtime. Keep the certificate delimiters on separate lines.
//! The compiled-in set contains 150 certificates with canonical PEM SHA-256
//! `12f4cd646968b72866b445b2850df3ac9e245031d15cdfa76d8ab51bde6f7c24`.

use std::sync::{Arc, OnceLock};

use rustls::{
    RootCertStore,
    pki_types::{CertificateDer, pem::PemObject},
};

use super::TlsConfigError;

const NODE_ROOT_CERTIFICATES_PEM: &str = include_str!("node-root-store.pem");
const NODE_ROOT_CERTIFICATE_COUNT: usize = 150;

pub(super) fn roots() -> Result<Arc<RootCertStore>, TlsConfigError> {
    static ROOTS: OnceLock<Result<Arc<RootCertStore>, TlsConfigError>> = OnceLock::new();

    ROOTS
        .get_or_init(|| {
            let mut roots = RootCertStore::empty();
            for cert in CertificateDer::pem_slice_iter(NODE_ROOT_CERTIFICATES_PEM.as_bytes()) {
                roots
                    .add(cert.map_err(|_| TlsConfigError::DefaultRootStore)?)
                    .map_err(|_| TlsConfigError::DefaultRootStore)?;
            }
            if roots.len() != NODE_ROOT_CERTIFICATE_COUNT {
                return Err(TlsConfigError::DefaultRootStore);
            }
            Ok(Arc::new(roots))
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn packaged_pem_loads_every_pinned_root() {
        assert_eq!(roots().unwrap().len(), NODE_ROOT_CERTIFICATE_COUNT);
        assert_eq!(
            format!(
                "{:x}",
                Sha256::digest(NODE_ROOT_CERTIFICATES_PEM.as_bytes())
            ),
            "12f4cd646968b72866b445b2850df3ac9e245031d15cdfa76d8ab51bde6f7c24"
        );
    }
}
