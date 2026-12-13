use opi_ai::test_support::faux::{FauxProvider, FauxResponse, faux_assistant_message, faux_text};
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::{Models, SimpleOptions};

use super::*;

fn request(session: &str, text: &str) -> Request {
    Request {
        model: "faux:faux-1".into(),
        session_id: Some(session.to_owned()),
        context: normalize_context(Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: vec![InputContent::Text {
                    text: text.to_owned(),
                }],
                timestamp_ms: 0,
            })],
            tools: Vec::new(),
        })
        .unwrap(),
        projection: Default::default(),
        max_tokens: None,
        temperature: None,
        sampling_params: None,
        thinking: Default::default(),
        stop_sequences: Vec::new(),
        metadata: None,
        cancel: Default::default(),
        timeout: None,
        extra_headers: Vec::new(),
        cache_retention: CacheRetention::default(),
        callbacks: Default::default(),
        telemetry_context: None,
        transport: Default::default(),
    }
}

async fn usage(faux: &FauxProvider, models: &Models, session: &str) -> (u32, u32) {
    faux.append_responses([faux_assistant_message([faux_text("ok")]).into()]);
    let result = models
        .stream_simple(
            faux.default_model(),
            request(session, "turn-1"),
            SimpleOptions::default(),
        )
        .result_after_cleanup()
        .await
        .unwrap();
    (
        result.usage.cache_read_tokens,
        result.usage.cache_write_tokens,
    )
}

#[test]
fn unpaced_faux_caches_and_cleans_on_a_timerless_tokio_runtime() {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async {
            let faux = FauxProvider::default();
            let mut models = Models::new();
            faux.register(&mut models).unwrap();
            assert_eq!(usage(&faux, &models, "local").await, (0, 3));
            assert_eq!(usage(&faux, &models, "local").await, (3, 0));
            models.cleanup_session_resources(None).await.unwrap();
            assert_eq!(usage(&faux, &models, "local").await, (0, 3));
            models.cleanup_session_resources(None).await.unwrap();
        });
}

#[tokio::test]
async fn cleanup_forgets_only_selected_prompt_and_fences_inflight_faux_writes() {
    for session in [Some("target"), None] {
        let mut models = Models::new();
        let mut other = Models::new();
        let faux = FauxProvider::default();
        faux.register(&mut models).unwrap();
        faux.register(&mut other).unwrap();
        assert_eq!(usage(&faux, &models, "target").await, (0, 3));
        assert_eq!(usage(&faux, &models, "control").await, (0, 3));
        assert_eq!(usage(&faux, &other, "target").await, (3, 0));

        let (started, started_rx) = tokio::sync::oneshot::channel();
        let (finish, finish_rx) = tokio::sync::oneshot::channel();
        faux.append_responses([FauxResponse::factory(move |_| async move {
            started.send(()).unwrap();
            finish_rx.await.unwrap();
            Ok(faux_assistant_message([faux_text("old")]))
        })]);
        let old = other.stream_simple(
            faux.default_model(),
            request("target", "different"),
            SimpleOptions::default(),
        );
        started_rx.await.unwrap();

        assert!(models.cleanup_session_resources(Some("")).await.is_err());
        assert_eq!(usage(&faux, &models, "target").await, (3, 0));
        models.cleanup_session_resources(session).await.unwrap();
        assert_eq!(usage(&faux, &other, "target").await, (0, 3));
        assert_eq!(
            usage(&faux, &other, "control").await,
            if session.is_some() { (3, 0) } else { (0, 3) }
        );
        finish.send(()).unwrap();
        let result = old.result_after_cleanup().await.unwrap();
        assert_eq!(
            opi_ai::message::assistant_content_text(&result.content),
            "old"
        );
        assert_eq!(usage(&faux, &other, "target").await, (3, 0));
        other.cleanup_session_resources(None).await.unwrap();
    }
}
