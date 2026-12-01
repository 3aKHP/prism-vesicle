//! Preserve status and request correlation for automatic loopback negotiation.
use std::{borrow::Cow, collections::HashMap, sync::Arc};

use futures_util::stream::BoxStream;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderName, HeaderValue};
use rmcp::{
    model::{ClientJsonRpcMessage, ClientRequest, ServerJsonRpcMessage},
    transport::streamable_http_client::{
        SseError, StreamableHttpClient, StreamableHttpError, StreamableHttpPostResponse,
    },
};
use sse_stream::Sse;

const MAX_DISCOVERY_BYTES: usize = 64 * 1024;
const SSE_LIMIT: usize = 512 * 1024;
type Error = StreamableHttpError<reqwest::Error>;

#[derive(Clone)]
pub(super) struct Client {
    pub http: reqwest::Client,
    pub check_discovery: bool,
}

fn refuse() -> Error {
    Error::UnexpectedServerResponse(Cow::Borrowed("unverified loopback discovery response"))
}

impl StreamableHttpClient for Client {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session: Option<Arc<str>>,
        auth: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, Error> {
        self.post_message_with_max_sse_event_size(uri, message, session, auth, headers, SSE_LIMIT)
            .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session: Option<Arc<str>>,
        auth: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
        max_event_size: usize,
    ) -> Result<StreamableHttpPostResponse, Error> {
        let ClientJsonRpcMessage::Request(request) = &message else {
            return self
                .http
                .post_message_with_max_sse_event_size(
                    uri,
                    message,
                    session,
                    auth,
                    headers,
                    max_event_size,
                )
                .await;
        };
        if !self.check_discovery || !matches!(request.request, ClientRequest::DiscoverRequest(_)) {
            return self
                .http
                .post_message_with_max_sse_event_size(
                    uri,
                    message,
                    session,
                    auth,
                    headers,
                    max_event_size,
                )
                .await;
        }
        if session.is_some() || auth.is_some() {
            return Err(refuse());
        }
        let headers: reqwest::header::HeaderMap = headers.into_iter().collect();
        let mut response = self
            .http
            .post(uri.as_ref())
            .headers(headers)
            .header(ACCEPT, "text/event-stream, application/json")
            .json(&message)
            .send()
            .await?;
        let mime = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|header| header.to_str().ok())
            .and_then(|header| header.split(';').next())
            .map(str::trim);
        if !response.status().is_success()
            || !mime.is_some_and(|value| value.eq_ignore_ascii_case("application/json"))
            || response.headers().contains_key("mcp-session-id")
        {
            return Err(refuse());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len() + chunk.len() > MAX_DISCOVERY_BYTES {
                return Err(refuse());
            }
            body.extend_from_slice(&chunk);
        }
        let reply: ServerJsonRpcMessage = serde_json::from_slice(&body).map_err(|_| refuse())?;
        match &reply {
            ServerJsonRpcMessage::Error(error) if error.id.as_ref() == Some(&request.id) => (),
            ServerJsonRpcMessage::Response(response) if response.id == request.id => (),
            _ => return Err(refuse()),
        }
        Ok(StreamableHttpPostResponse::Json(reply, None))
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session: Arc<str>,
        auth: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), Error> {
        self.http.delete_session(uri, session, auth, headers).await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session: Option<Arc<str>>,
        last: Option<String>,
        auth: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, Error> {
        self.get_stream_with_max_sse_event_size(uri, session, last, auth, headers, SSE_LIMIT)
            .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session: Option<Arc<str>>,
        last: Option<String>,
        auth: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
        max_event_size: usize,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, Error> {
        self.http
            .get_stream_with_max_sse_event_size(uri, session, last, auth, headers, max_event_size)
            .await
    }
}
