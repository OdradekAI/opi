use std::collections::HashMap;
use std::sync::Mutex;

use futures_util::future::{BoxFuture, Shared};
use futures_util::{FutureExt, StreamExt, stream};
use tokio_util::sync::CancellationToken;

use crate::auth::ResolvedAuth;
use crate::message::AssistantMessage;
use crate::provider::operation::{DeferredApi, DeferredCancelCall, DeferredFetchCall};
use crate::provider::{
    EventStream, ProviderError, ProviderErrorSummary, Request, validate_request_structure_for_model,
};
use crate::stream::StopReason;
use crate::types::deferred::DeferredHandle;
use crate::{ApiId, ModelInfo};

use super::usage::DeferredPrompt;
use super::{Core, FauxProvider, FauxResponse, ResponseStep, events, finalize, resolve, unique_id};

type Completion = Shared<BoxFuture<'static, Result<AssistantMessage, ProviderError>>>;

#[derive(Default)]
pub(super) struct DeferredJobs(Mutex<HashMap<String, Job>>);

struct Job {
    handle: DeferredHandle,
    pending_fetches: u64,
    cancel: CancellationToken,
    // A local fetch can be dropped without discarding the in-progress job.
    // The future only runs while a caller polls it, and concurrent ready
    // fetches take the same result without executing the script twice.
    completion: Option<Completion>,
}

impl Job {
    fn matches(&self, handle: &DeferredHandle) -> bool {
        self.handle.provider == handle.provider
            && self.handle.api == handle.api
            && self.handle.model_id == handle.model_id
    }
}

enum Status {
    Pending(DeferredHandle),
    Ready(Completion, CancellationToken),
}

pub(super) fn pending(mut message: AssistantMessage, handle: DeferredHandle) -> AssistantMessage {
    message.stop_reason = StopReason::Deferred;
    message.deferred = Some(Box::new(handle));
    message
}

fn unknown(handle: &DeferredHandle) -> ProviderError {
    ProviderError::Config(ProviderErrorSummary::sanitized(format!(
        "Unknown faux deferred response: {}",
        handle.id
    )))
}

fn cancelled(handle: &DeferredHandle) -> ProviderError {
    ProviderError::Config(ProviderErrorSummary::sanitized(format!(
        "Faux deferred response was cancelled: {}",
        handle.id
    )))
}

impl Core {
    pub(super) fn submit(
        &self,
        step: FauxResponse,
        model: ModelInfo,
        request: Request,
    ) -> DeferredHandle {
        let handle = DeferredHandle {
            provider: self.provider.clone(),
            model_id: model.id.clone(),
            api: self.api.as_str().to_owned(),
            id: unique_id("deferred"),
            expires_at_ms: None,
            poll_after_ms: self.poll_after_ms,
            data: None,
        };
        let mut identity = self.assistant(&model.id);
        let cancel = request.cancel.clone();
        let prompt_cache = self.prompt_cache.clone();
        let completion = match step.0 {
            ResponseStep::Message(message) => {
                let prompt = DeferredPrompt::from_request(&request);
                async move {
                    let usage = prompt.finish(&prompt_cache, &message.content);
                    Ok(finalize(*message, &mut identity, usage))
                }
                .boxed()
            }
            ResponseStep::Factory(factory) => {
                let script = self.script.clone();
                async move {
                    let cache = prompt_cache.begin(&request);
                    resolve(
                        FauxResponse(ResponseStep::Factory(factory)),
                        model,
                        request,
                        &mut identity,
                        &script,
                        cache.as_ref(),
                    )
                    .await
                }
                .boxed()
            }
        }
        .shared();
        self.jobs.0.lock().unwrap().insert(
            handle.id.clone(),
            Job {
                handle: handle.clone(),
                pending_fetches: self.pending_fetches,
                cancel,
                completion: Some(completion),
            },
        );
        handle
    }
}

impl DeferredJobs {
    fn status(&self, handle: &DeferredHandle) -> Result<Status, ProviderError> {
        let mut jobs = self.0.lock().unwrap();
        let job = jobs
            .get_mut(&handle.id)
            .filter(|job| job.matches(handle))
            .ok_or_else(|| unknown(handle))?;
        let completion = job.completion.as_ref().ok_or_else(|| cancelled(handle))?;
        if job.pending_fetches > 0 {
            job.pending_fetches -= 1;
            Ok(Status::Pending(job.handle.clone()))
        } else {
            Ok(Status::Ready(completion.clone(), job.cancel.clone()))
        }
    }

    fn cancel(&self, handle: &DeferredHandle) -> Result<(), ProviderError> {
        let (cancel, completion) = {
            let mut jobs = self.0.lock().unwrap();
            let Some(job) = jobs.get_mut(&handle.id) else {
                return Ok(());
            };
            if !job.matches(handle) {
                return Err(unknown(handle));
            }
            (job.cancel.clone(), job.completion.take())
        };
        cancel.cancel();
        drop(completion);
        Ok(())
    }
}

pub(super) struct FauxDeferred {
    pub(super) provider: FauxProvider,
}

impl DeferredApi<()> for FauxDeferred {
    fn api_id(&self) -> &ApiId {
        self.provider.api_id()
    }

    fn provider_id(&self) -> &str {
        self.provider.provider_id()
    }

    fn model_id(&self) -> &str {
        &self.provider.models()[0].id
    }

    fn default_options(&self) {}

    fn submit_prepared(&self, request: Request, (): &(), _auth: ResolvedAuth) -> EventStream {
        let model_id = request
            .model
            .split_once(':')
            .map_or(request.model.as_str(), |(_, model)| model);
        let model = self
            .provider
            .models()
            .iter()
            .find(|model| model.id == model_id)
            .expect("deferred registration selected a declared Faux model");
        let setup = if request.cancel.is_cancelled() {
            Err(ProviderError::Cancelled)
        } else {
            validate_request_structure_for_model(self.provider_id(), Some(model), &request)
        };
        match setup {
            Ok(()) => self.provider.call(model.clone(), request, true),
            Err(error) => Box::pin(stream::iter([Err(error)])),
        }
    }

    fn fetch_prepared(
        &self,
        handle: &DeferredHandle,
        (): &(),
        _auth: ResolvedAuth,
        call: DeferredFetchCall,
    ) -> EventStream {
        let core = self.provider.0.clone();
        core.script.lock().unwrap().state.deferred_fetch_count += 1;
        let handle = handle.clone();
        let empty = core.assistant(&handle.model_id);
        async move {
            if let Err(error) = call.callbacks.notify_response_async(200, &[]).await {
                return events::failed(error, empty);
            }
            let message = match core.jobs.status(&handle) {
                Ok(Status::Pending(handle)) => pending(empty, handle),
                Ok(Status::Ready(completion, cancel)) => {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return events::failed(cancelled(&handle), empty),
                        result = completion => match result {
                            Ok(message) => message,
                            Err(error) => return events::failed_after_start(error, empty),
                        }
                    }
                }
                Err(error) => return events::failed(error, empty),
            };
            events::stream_response(message, core.pacing, call.cancel)
        }
        .flatten_stream()
        .boxed()
    }

    fn cancel_prepared<'a>(
        &'a self,
        handle: &'a DeferredHandle,
        (): &'a (),
        _auth: ResolvedAuth,
        call: DeferredCancelCall,
    ) -> BoxFuture<'a, Result<(), ProviderError>> {
        Box::pin(async move {
            let core = &self.provider.0;
            core.jobs.cancel(handle)?;
            core.script
                .lock()
                .unwrap()
                .state
                .cancelled_deferred
                .push(handle.clone());
            call.callbacks.notify_response_async(200, &[]).await
        })
    }
}
