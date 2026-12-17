use std::sync::Arc;

use anyhow::{Context, Result};
use axum::body::Body;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use rustls::{
    DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, ServerName, UnixTime},
};

use crate::{
    config::{Config, PanelConfig},
    net::NetworkHistory,
    route::Route,
};

pub type ProxyClient = Client<HttpsConnector<HttpConnector>, Body>;

pub struct AppState {
    pub config: Arc<Config>,
    pub routes: Arc<Vec<Route>>,
    pub client: ProxyClient,
    pub panel: Option<Arc<PanelState>>,
}

pub struct PanelState {
    pub config: PanelConfig,
    pub network: Arc<NetworkHistory>,
}

pub fn build_client(allow_insecure_upstream: bool) -> Result<ProxyClient> {
    let builder = HttpsConnectorBuilder::new();
    let builder = if allow_insecure_upstream {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let algorithms = provider.signature_verification_algorithms;
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .context("configuring upstream TLS versions")?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(TrustAnyCertificate(algorithms)))
            .with_no_client_auth();
        builder.with_tls_config(tls)
    } else {
        builder
            .with_native_roots()
            .context("loading native TLS roots")?
    };
    let connector = builder
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .build();
    Ok(Client::builder(TokioExecutor::new()).build(connector))
}

/// Accepts any upstream certificate. Only used when
/// `server.allow_insecure_upstream` is enabled.
#[derive(Debug)]
struct TrustAnyCertificate(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for TrustAnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    // The certificate is not authenticated, but the handshake still has to
    // prove possession of its corresponding private key.
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}
