//! Encrypted connections. All of the protocol and its cryptography is that of `rustls`.

use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;

use aws_lc_rs::digest;
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, DigitallySignedStruct, RootCertStore, ServerConfig, ServerConnection, SignatureScheme, StreamOwned,
};

use crate::disk::check_private;
use crate::error::{Res, pg_err};
use crate::net::Socket;

/// What encrypted connections of clients need.
pub struct Identity {
    pub config: Arc<ServerConfig>,
    /// The hash of the certificate, to which clients can tie their login: see [`end_point`].
    pub end_point: Option<Vec<u8>>,
}

/// The next value in DER: what is in it, and what follows it.
fn der(raw: &[u8]) -> Option<(&[u8], &[u8])> {
    let (first, rest) = raw.get(1..)?.split_first()?;
    // A short length is the byte itself, a longer one has so many bytes of its own.
    let Some(more) = first.checked_sub(0x80) else { return rest.split_at_checked(usize::from(*first)) };
    let (len, rest) = rest.split_at_checked(usize::from(more)).filter(|_| (1..=4).contains(&more))?;
    rest.split_at_checked(len.iter().fold(0, |n, b| n << 8 | usize::from(*b)))
}

/// The channel binding `tls-server-end-point` (RFC 5929) of a certificate: its hash by the function of its signature, but
/// at least SHA-256. `None` if that is not defined, as for Ed25519.
pub fn end_point(cert: &[u8]) -> Option<Vec<u8>> {
    let (inner, _) = der(cert)?;
    let (_, behind) = der(inner)?;
    let (algorithm, _) = der(behind)?;
    let (oid, _) = der(algorithm)?;
    let hash = match oid {
        // RSA with MD5, SHA-1, SHA-256, SHA-384 and SHA-512
        [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 4 | 5 | 11] => &digest::SHA256,
        [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 12] => &digest::SHA384,
        [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 13] => &digest::SHA512,
        // ECDSA with SHA-1, SHA-256, SHA-384 and SHA-512
        [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 1] | [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 3, 2] => &digest::SHA256,
        [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 3, 3] => &digest::SHA384,
        [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 3, 4] => &digest::SHA512,
        _ => return None,
    };
    Some(digest::digest(hash, cert).as_ref().to_vec())
}

/// Accepts a server whose certificate is among some that are known, or was issued by one of them for its name.
#[derive(Debug)]
struct Known {
    certs: Vec<CertificateDer<'static>>,
    issued: Arc<WebPkiServerVerifier>,
}

impl ServerCertVerifier for Known {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if self.certs.iter().any(|c| c.as_ref() == cert.as_ref()) {
            return Ok(ServerCertVerified::assertion());
        }
        self.issued.verify_server_cert(cert, chain, name, ocsp, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.issued.verify_tls12_signature(message, cert, signature)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.issued.verify_tls13_signature(message, cert, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.issued.supported_verify_schemes()
    }
}

/// For connections to a server whose certificate, or that of its issuer, is in this file (PEM).
pub fn trust(path: &Path) -> Res<Arc<ClientConfig>> {
    let bad = |what: &dyn std::fmt::Display| {
        pg_err("F0000", format!("cannot use the certificates in \"{}\": {what}", path.display()))
    };
    let certs = CertificateDer::pem_file_iter(path).and_then(Iterator::collect::<Result<Vec<_>, _>>);
    let certs = certs.map_err(|e| bad(&e))?;
    let mut roots = RootCertStore::empty();
    for c in &certs {
        roots.add(c.clone()).map_err(|e| bad(&e))?;
    }
    if certs.is_empty() {
        return Err(bad(&"there are none"));
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let issued = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), Arc::clone(&provider));
    let known = Known { certs, issued: issued.build().map_err(|e| bad(&e))? };
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| bad(&e))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(known))
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Read a certificate with its chain, and its key. Both files are in PEM format.
pub fn load(cert: &Path, key: &Path) -> Res<Identity> {
    let bad = |path: &Path, what: &dyn std::fmt::Display| {
        pg_err("F0000", format!("cannot use \"{}\" for TLS: {what}", path.display()))
    };
    check_private(key)?;
    let chain = CertificateDer::pem_file_iter(cert)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .map_err(|e| bad(cert, &e))?;
    if chain.is_empty() {
        return Err(bad(cert, &"there is no certificate in it"));
    }
    let end_point = end_point(&chain[0]);
    let key_der = PrivateKeyDer::from_pem_file(key).map_err(|e| bad(key, &e))?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| bad(cert, &e))?
        .with_no_client_auth()
        .with_single_cert(chain, key_der)
        .map_err(|e| bad(cert, &e))?;
    config.alpn_protocols = vec![b"postgresql".to_vec()];
    Ok(Identity { config: Arc::new(config), end_point })
}

/// The connection to a client.
pub enum Stream {
    Plain(Socket),
    Tls(Box<StreamOwned<ServerConnection, Socket>>),
}

impl Stream {
    /// Go on encrypted.
    pub fn encrypt(&mut self, config: Arc<ServerConfig>) -> io::Result<()> {
        if let Stream::Plain(s) = self {
            let conn = ServerConnection::new(config).map_err(io::Error::other)?;
            *self = Stream::Tls(Box::new(StreamOwned::new(conn, s.again())));
        }
        Ok(())
    }

    pub fn is_tls(&self) -> bool {
        matches!(self, Stream::Tls(_))
    }

    pub fn socket(&mut self) -> &mut Socket {
        match self {
            Stream::Plain(s) => s,
            Stream::Tls(s) => &mut s.sock,
        }
    }

    /// Say goodbye, so that the client can tell this from an attack.
    pub fn close(&mut self) {
        if let Stream::Tls(s) = self {
            s.conn.send_close_notify();
            let _ = s.flush();
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => match s.read(buf) {
                // Many clients just close the connection.
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
                r => r,
            },
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}
