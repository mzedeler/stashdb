//! Issues certificates to the servers of a cluster.

use std::path::{Path, PathBuf};

use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair, KeyUsagePurpose,
    date_time_ymd,
};

pub struct Authority(CertifiedIssuer<'static, KeyPair>);

impl std::fmt::Debug for Authority {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Authority")
    }
}

impl Authority {
    pub fn new() -> Self {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let key = KeyPair::generate().unwrap();
        Self(CertifiedIssuer::self_signed(params, key).unwrap())
    }

    pub fn certificate(&self) -> String {
        self.0.pem()
    }

    /// Writes the files that a server needs: the certificate of the authority, its own, and
    /// the key.
    pub fn issue(&self, directory: &Path, host: &str, has_expired: bool) -> [PathBuf; 3] {
        let mut params = CertificateParams::new([host.to_owned()]).unwrap();
        if has_expired {
            params.not_after = date_time_ymd(2020, 1, 1);
        }
        let key = KeyPair::generate().unwrap();
        let certificate = params.signed_by(&key, &self.0).unwrap();
        std::fs::create_dir_all(directory).unwrap();
        [
            ("ca.pem", self.certificate()),
            ("server.pem", certificate.pem()),
            ("server.key", key.serialize_pem()),
        ]
        .map(|(name, content)| {
            let path = directory.join(name);
            std::fs::write(&path, content).unwrap();
            path
        })
    }
}
