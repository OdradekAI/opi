//! HTTP credential origins use a CONNECT tunnel, as in Gaxios. Reqwest
//! already tunnels HTTPS origins, but forwards HTTP in absolute form.

use base64::{Engine, engine::general_purpose::STANDARD};
use http::{HeaderValue, Method, Request, StatusCode, Uri, header};
use hyper::client::conn::http1;
use hyper::rt::{Read, Write};
use hyper_util::rt::TokioIo;
use reqwest::Body;
use rustls::pki_types::ServerName;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use url::Url;

use super::native::{AdcHttpResponse, AdcSourceHttpError, read_response};
use crate::tls::TlsOptions;

use AdcSourceHttpError::Network;

pub(super) struct HttpCredentialTunnel {
    proxy: Url,
    authorization: Option<HeaderValue>,
    tls: Option<TlsConnector>,
}

impl HttpCredentialTunnel {
    pub(super) fn new(proxy: Url, tls: TlsOptions) -> Result<Self, AdcSourceHttpError> {
        let authorization = if !proxy.username().is_empty() || proxy.password().is_some() {
            let user = percent_encoding::percent_decode_str(proxy.username())
                .decode_utf8()
                .map_err(|_| Network)?;
            let password = percent_encoding::percent_decode_str(proxy.password().unwrap_or(""))
                .decode_utf8()
                .map_err(|_| Network)?;
            let encoded = STANDARD.encode(format!("{user}:{password}"));
            let mut value =
                HeaderValue::from_str(&format!("Basic {encoded}")).map_err(|_| Network)?;
            value.set_sensitive(true);
            Some(value)
        } else {
            None
        };
        let tls = if proxy.scheme() == "https" {
            let config = tls.http1_only().freeze().map_err(|_| Network)?.config;
            Some(TlsConnector::from(std::sync::Arc::new(config)))
        } else {
            None
        };
        Ok(Self {
            proxy,
            authorization,
            tls,
        })
    }

    pub(super) async fn send(
        &self,
        mut request: Request<Body>,
    ) -> Result<AdcHttpResponse, AdcSourceHttpError> {
        let origin = request.uri();
        let host = origin.host().ok_or(Network)?;
        let port = origin.port_u16().unwrap_or(80);
        let authority = format!("{host}:{port}");
        let mut connect = Request::builder()
            .method(Method::CONNECT)
            .uri(
                Uri::builder()
                    .authority(authority.as_str())
                    .build()
                    .map_err(|_| Network)?,
            )
            .header(header::HOST, authority);
        if let Some(auth) = &self.authorization {
            connect = connect.header(header::PROXY_AUTHORIZATION, auth);
        }
        let connect = connect.body(Body::from(Vec::new())).map_err(|_| Network)?;

        let host = HeaderValue::from_str(origin.authority().ok_or(Network)?.as_str())
            .map_err(|_| Network)?;
        let path = origin.path_and_query().cloned().ok_or(Network)?;
        *request.uri_mut() = Uri::from(path);
        request.headers_mut().entry(header::HOST).or_insert(host);
        request.headers_mut().remove(header::PROXY_AUTHORIZATION);

        let proxy_host = self
            .proxy
            .host_str()
            .ok_or(Network)?
            .trim_matches(['[', ']']);
        let proxy_port = self.proxy.port_or_known_default().ok_or(Network)?;
        let tcp = TcpStream::connect((proxy_host, proxy_port))
            .await
            .map_err(|_| Network)?;
        if let Some(tls) = &self.tls {
            let server_name = ServerName::try_from(proxy_host.to_owned()).map_err(|_| Network)?;
            let stream = tls.connect(server_name, tcp).await.map_err(|_| Network)?;
            exchange(TokioIo::new(stream), connect, request).await
        } else {
            exchange(TokioIo::new(tcp), connect, request).await
        }
    }
}

async fn exchange(
    proxy: impl Read + Write + Unpin + Send + 'static,
    connect: Request<Body>,
    request: Request<Body>,
) -> Result<AdcHttpResponse, AdcSourceHttpError> {
    let (mut sender, connection) = http1::handshake(proxy).await.map_err(|_| Network)?;
    let (_, tunnel) = tokio::try_join!(
        async { connection.with_upgrades().await.map_err(|_| Network) },
        async {
            let response = sender.send_request(connect).await.map_err(|_| Network)?;
            if response.status() != StatusCode::OK {
                return Err(Network);
            }
            hyper::upgrade::on(response).await.map_err(|_| Network)
        }
    )?;

    let (mut sender, connection) = http1::handshake(tunnel).await.map_err(|_| Network)?;
    let exchange = async {
        let response = sender.send_request(request).await.map_err(|_| Network)?;
        read_response(response.map(Body::wrap).into()).await
    };
    tokio::pin!(exchange);
    // Keeping both futures here closes the tunnel on completion, timeout or
    // cancellation without leaving a connection task running.
    tokio::select! {
        result = &mut exchange => result,
        _ = connection => exchange.await,
    }
}
