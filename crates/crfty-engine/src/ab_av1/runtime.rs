use std::{
    sync::{
        Arc, Mutex,
        mpsc::{self, Sender},
    },
    thread,
};

use super::{
    operation,
    types::{
        EncodeRequest, EncodeTelemetry, JobTerminal, RuntimeStartError, SearchOutcome,
        SearchRequest, SearchTelemetry, ShutdownError, StartJobError,
    },
};
use crate::{
    job::{Cancellation, CancellationSource, JobHandle, JobTask, Progress},
    tools::MediaTools,
};

#[cfg(feature = "contract-test-fixture")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FaultInjection {
    #[default]
    None,
    PanicAfterFirstProgress,
}

type JobSlot = Arc<Mutex<Option<CancellationSource>>>;

struct OccupiedSlot(JobSlot);

impl Drop for OccupiedSlot {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}

pub struct AbAv1Runtime {
    sender: Option<Sender<JobTask>>,
    active: JobSlot,
    worker: Option<thread::JoinHandle<()>>,
}

impl AbAv1Runtime {
    pub fn start() -> Result<Self, RuntimeStartError> {
        let (sender, receiver) = mpsc::channel::<JobTask>();
        let worker = thread::Builder::new()
            .name("crfty-ab-av1-runtime".into())
            .spawn(move || {
                while let Ok(task) = receiver.recv() {
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(task)).is_err() {
                        tracing::error!("encoder job panicked before publishing its report");
                    }
                }
            })
            .map_err(|error| {
                RuntimeStartError(format!("failed to start ab-av1 runtime: {error}"))
            })?;
        Ok(Self {
            sender: Some(sender),
            active: JobSlot::default(),
            worker: Some(worker),
        })
    }

    pub fn start_search(
        &self,
        tools: MediaTools,
        request: SearchRequest,
    ) -> Result<JobHandle<JobTerminal<SearchOutcome>, SearchTelemetry>, StartJobError> {
        validate_search_request(&request)?;
        self.start_job(tools, move |tools, token, progress| {
            operation::run_search(tools, request, token, progress)
        })
    }

    pub fn start_encode(
        &self,
        tools: MediaTools,
        request: EncodeRequest,
    ) -> Result<JobHandle<JobTerminal<()>, EncodeTelemetry>, StartJobError> {
        self.start_encode_inner(
            tools,
            request,
            #[cfg(feature = "contract-test-fixture")]
            FaultInjection::None,
        )
    }

    #[cfg(feature = "contract-test-fixture")]
    pub fn start_encode_with_fault(
        &self,
        tools: MediaTools,
        request: EncodeRequest,
        fault: FaultInjection,
    ) -> Result<JobHandle<JobTerminal<()>, EncodeTelemetry>, StartJobError> {
        self.start_encode_inner(tools, request, fault)
    }

    fn start_encode_inner(
        &self,
        tools: MediaTools,
        request: EncodeRequest,
        #[cfg(feature = "contract-test-fixture")] fault: FaultInjection,
    ) -> Result<JobHandle<JobTerminal<()>, EncodeTelemetry>, StartJobError> {
        validate_encode_request(&request)?;
        self.start_job(tools, move |tools, token, progress| {
            operation::run_encode(
                tools,
                request,
                token,
                progress,
                #[cfg(feature = "contract-test-fixture")]
                fault,
            )
        })
    }

    fn start_job<T: Send + 'static, P: Clone + Send + 'static>(
        &self,
        tools: MediaTools,
        operation: impl FnOnce(MediaTools, Cancellation, Progress<P>) -> JobTerminal<T> + Send + 'static,
    ) -> Result<JobHandle<JobTerminal<T>, P>, StartJobError> {
        let sender = self.sender.as_ref().ok_or(StartJobError::ShuttingDown)?;
        validate_tool("ab-av1", &tools.ab_av1)?;
        validate_tool("ffmpeg", &tools.ffmpeg)?;
        validate_tool("ffprobe", &tools.ffprobe)?;
        let cancellation = CancellationSource::new();
        {
            let mut active = self
                .active
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if active.is_some() {
                return Err(StartJobError::Busy);
            }
            *active = Some(cancellation.clone());
        }
        let slot = OccupiedSlot(Arc::clone(&self.active));
        let (handle, task) = JobHandle::prepare(cancellation, move |token, progress| {
            let _slot = slot;
            operation(tools, token, progress)
        });
        sender.send(task).map_err(|_| StartJobError::ShuttingDown)?;
        Ok(handle)
    }

    pub fn shutdown(mut self) -> Result<(), ShutdownError> {
        self.stop_and_join()
    }

    fn stop_and_join(&mut self) -> Result<(), ShutdownError> {
        if let Some(cancellation) = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            cancellation.cancel();
        }
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| ShutdownError("the ab-av1 runtime thread panicked".into()))?;
        }
        Ok(())
    }
}

impl Drop for AbAv1Runtime {
    fn drop(&mut self) {
        if let Err(error) = self.stop_and_join() {
            tracing::error!(%error, "encoder runtime shutdown failed");
        }
    }
}

fn validate_tool(name: &'static str, path: &std::path::Path) -> Result<(), StartJobError> {
    if path.is_absolute() && path.is_file() {
        Ok(())
    } else {
        Err(StartJobError::InvalidTool {
            name,
            path: path.to_owned(),
        })
    }
}

fn validate_search_request(request: &SearchRequest) -> Result<(), StartJobError> {
    if !request.target_vmaf.is_finite()
        || !(0.0..=f32::from(crfty_core::MAX_VMAF_SCORE)).contains(&request.target_vmaf)
    {
        return Err(StartJobError::InvalidRequest {
            reason: "target VMAF must be finite and in 0..=100".to_owned(),
        });
    }
    if !request.max_encoded_percent.is_finite() || request.max_encoded_percent <= 0.0 {
        return Err(StartJobError::InvalidRequest {
            reason: "maximum encoded percent must be positive and finite".to_owned(),
        });
    }
    if request.preset > crfty_core::MAX_ENCODING_PRESET
        || request.samples == Some(0)
        || request.sample_duration.is_zero()
    {
        return Err(StartJobError::InvalidRequest {
            reason: "preset and sample settings are outside the supported range".to_owned(),
        });
    }
    Ok(())
}

fn validate_encode_request(request: &EncodeRequest) -> Result<(), StartJobError> {
    if !request.crf.is_finite()
        || request.crf < 0.0
        || request.preset > crfty_core::MAX_ENCODING_PRESET
    {
        return Err(StartJobError::InvalidRequest {
            reason: "CRF must be non-negative and finite and preset must be supported".to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, time::Duration};

    use crfty_core::DecodeMode;

    use super::{validate_encode_request, validate_search_request};
    use crate::{
        ab_av1::{EncodeRequest, SearchRequest},
        job::Progress,
    };

    #[test]
    fn closing_runtime_rejects_new_jobs() -> Result<(), Box<dyn std::error::Error>> {
        let mut runtime = super::AbAv1Runtime::start()?;
        runtime.stop_and_join()?;
        let executable = std::env::current_exe()?;
        let tools = crate::tools::MediaTools {
            ab_av1: executable.clone(),
            ffmpeg: executable.clone(),
            ffprobe: executable,
        };
        assert!(matches!(
            runtime.start_job(
                tools,
                |_, _, _: Progress<()>| super::JobTerminal::Completed(())
            ),
            Err(super::StartJobError::ShuttingDown)
        ));
        Ok(())
    }

    #[test]
    fn rejects_non_finite_adapter_requests() {
        let search = SearchRequest {
            background_cores: None,
            scratch: std::env::temp_dir(),
            input: PathBuf::from("input.mkv"),
            target_vmaf: f32::NAN,
            max_encoded_percent: 80.0,
            preset: 6,
            samples: None,
            sample_duration: Duration::from_secs(20),
            thorough: false,
            decode_mode: DecodeMode::Software,
        };
        assert!(validate_search_request(&search).is_err());
        let encode = EncodeRequest {
            input: PathBuf::from("input.mkv"),
            output: PathBuf::from("output.mkv"),
            crf: f32::INFINITY,
            preset: 6,
            decode_mode: DecodeMode::Software,
        };
        assert!(validate_encode_request(&encode).is_err());
    }
}
