//! Shared connection pool per configured route. No proxy, redirects or
//! implicit authentication. The same URI validation applies to both paths.
use super::*;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::{TokioExecutor, TokioTimer};

pub(super) type HttpClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

fn client() -> HttpClient {
    let connector = HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http()
        .enable_http1()
        .build();
    Client::builder(TokioExecutor::new())
        .pool_timer(TokioTimer::new())
        .build(connector)
}

impl crate::AsyncInference for ChatModel {
    fn infer_async<'a>(
        &'a self,
        request: ModelRequest,
        cancelled: &'a AtomicBool,
    ) -> aios_kernel::ServiceFuture<'a, Result<InferenceResult>> {
        Box::pin(async move {
            let cancelled = || cancelled.load(Ordering::Acquire);
            let prepared =
                self.prepare_inference(request, None, Duration::from_secs(30), None, &cancelled)?;
            if cancelled() {
                return Err("model request cancelled".into());
            }
            let response = tokio::time::timeout(prepared.timeout, self.send_async(prepared))
                .await
                .map_err(|_| "model request timed out")??;
            if cancelled() {
                return Err("model request cancelled".into());
            }
            Self::decode_inference(response)
        })
    }
}

impl ChatModel {
    async fn send_async(&self, request: PreparedRequest) -> Result<Completion> {
        let mut post = ureq::http::Request::post(self.endpoint.clone())
            .header("Content-Type", "application/json; charset=utf-8");
        if let Some(token) = &self.authorization {
            let mut header = ureq::http::HeaderValue::from_str(token)?;
            header.set_sensitive(true);
            post = post.header("Authorization", header);
        }
        let post = post.body(Full::new(Bytes::from(request.body)))?;
        let response = self.async_client.get_or_init(client).request(post).await?;
        let status = response.status();
        if !status.is_success() {
            if let Some(overflow) = request.overflow
                && matches!(status.as_u16(), 400 | 413)
                && let Ok(body) = Limited::new(response.into_body(), 64 * 1024)
                    .collect()
                    .await
                && let Ok(error) = serde_json::from_slice::<Value>(&body.to_bytes())
                && matches!(
                    error["error"]["code"].as_str(),
                    Some("context_length_exceeded" | "context_window_exceeded")
                )
            {
                return Err(ContextOverflow {
                    source: ContextOverflowSource::Provider,
                    ..overflow
                }
                .into());
            }
            return Err(format!("model endpoint returned HTTP {status}").into());
        }
        let body = Limited::new(response.into_body(), 2 * 1024 * 1024)
            .collect()
            .await?;
        Ok(serde_json::from_slice(&body.to_bytes())?)
    }
}
