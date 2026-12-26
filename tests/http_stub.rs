use std::sync::{Arc, Mutex};

use yorishiro::services::embedding::{
    EmbeddingProvider, OpenAiCompatibleConfig, OpenAiCompatibleProvider,
};

use axum::Router;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};

/// Owns an external HTTP boundary for one test, including panic-safe shutdown.
pub(crate) struct HttpStub {
    pub(crate) url: String,
    task: JoinHandle<()>,
}

impl HttpStub {
    pub(crate) async fn stalled() -> Self {
        Self::stalled_after_response("").await
    }

    pub(crate) async fn stalled_after_response(response: &'static str) -> Self {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind stalled HTTP stub");
        let url = format!("http://{}", listener.local_addr().expect("stub address"));
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept stalled request");
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                headers.push(
                    socket
                        .read_u8()
                        .await
                        .expect("read stalled request headers"),
                );
            }
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write partial HTTP response");
            std::future::pending::<()>().await;
            drop(socket);
        });
        Self { url, task }
    }

    pub(crate) async fn raw(response: String) -> Self {
        Self::raw_with_request(response).await.0
    }

    pub(crate) async fn raw_with_request(
        response: String,
    ) -> (Self, tokio::sync::oneshot::Receiver<Vec<u8>>) {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind raw HTTP stub");
        let url = format!("http://{}", listener.local_addr().expect("stub address"));
        let (sent, received) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept HTTP request");
            let mut request = Vec::new();
            let mut buffer = [0; 4096];
            loop {
                let read = socket.read(&mut buffer).await.expect("read HTTP request");
                assert!(read > 0, "request ended before its declared body");
                request.extend_from_slice(&buffer[..read]);
                let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") else {
                    continue;
                };
                let length = String::from_utf8_lossy(&request[..end])
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .map_or(0, |(_, value)| value.trim().parse::<usize>().unwrap());
                if request.len() >= end + 4 + length {
                    break;
                }
            }
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write raw HTTP response");
            let _ = sent.send(request);
        });
        (Self { url, task }, received)
    }

    pub(crate) async fn start(router: Router) -> Self {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind external HTTP stub");
        let url = format!("http://{}", listener.local_addr().expect("stub address"));
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("serve external HTTP stub");
        });
        Self { url, task }
    }
}

impl Drop for HttpStub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The configuration of an OpenAI-compatible provider pointed at a stub.
pub(crate) fn openai_config(
    base_url: &str,
    model: &str,
    dimensions: usize,
) -> OpenAiCompatibleConfig {
    OpenAiCompatibleConfig {
        base_url: base_url.into(),
        api_key: "test-key".into(),
        model: model.into(),
        dimensions,
        send_dimensions_param: false,
        query_instruction: String::new(),
        document_prefix: String::new(),
    }
}

pub(crate) fn openai_provider(
    base_url: &str,
    model: &str,
    dimensions: usize,
) -> OpenAiCompatibleProvider {
    OpenAiCompatibleProvider::new(openai_config(base_url, model, dimensions))
}

/// The embeddings response for the request `body`, with `vector` chosen for each input.
pub(crate) fn embeddings(
    body: &serde_json::Value,
    mut vector: impl FnMut(&serde_json::Value) -> Vec<f32>,
) -> axum::Json<serde_json::Value> {
    let data = body["input"]
        .as_array()
        .expect("embedding inputs")
        .iter()
        .enumerate()
        .map(|(index, input)| serde_json::json!({"index": index, "embedding": vector(input)}))
        .collect::<Vec<_>>();
    axum::Json(serde_json::json!({ "data": data }))
}

pub(crate) async fn keyword_provider(
    width: usize,
) -> (
    Arc<dyn EmbeddingProvider>,
    HttpStub,
    Arc<Mutex<Vec<String>>>,
) {
    let inputs = Arc::new(Mutex::new(Vec::new()));
    let captured = inputs.clone();
    let server = HttpStub::start(Router::new().route(
        "/embeddings",
        axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
            let captured = captured.clone();
            async move {
                embeddings(&body, |text| {
                    let text = text.as_str().expect("text input");
                    captured.lock().unwrap().push(text.to_owned());
                    let axis = ["alpha", "beta", "gamma"]
                        .iter()
                        .position(|word| text.contains(word))
                        .unwrap_or(3);
                    let mut vector = vec![0.0_f32; width];
                    vector[axis] = 1.0;
                    vector
                })
            }
        }),
    ))
    .await;
    let provider = openai_provider(&server.url, "keyword-test-provider", width);
    (Arc::new(provider), server, inputs)
}

pub(crate) async fn unavailable_provider() -> (Arc<dyn EmbeddingProvider>, HttpStub) {
    let server = HttpStub::start(Router::new().route(
        "/embeddings",
        axum::routing::post(|| async {
            (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "private upstream diagnostic",
            )
        }),
    ))
    .await;
    let provider = openai_provider(&server.url, "unavailable-test-model", 768);
    (Arc::new(provider), server)
}
