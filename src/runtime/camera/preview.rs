use super::{Camera, ParameterScope};
use crate::{
    config::{DeviceProfile, validate_format},
    pipeline::{Pipeline, PipelineConfig},
    runtime::{
        Output,
        diagnostics::{Diagnostics, unix_ms},
        session::{Session, lock},
    },
    v4l::{CaptureEvent, CaptureSpec, FormatRequest},
};
use anyhow::{Context, Result};
use std::{borrow::Cow, sync::Arc, time::Instant};

const CAPTURE_POLL_TIMEOUT_MS: i32 = 20;

enum PreviewPlan {
    Registered {
        request: FormatRequest,
        pipeline: PipelineConfig,
    },
    Explicit(FormatRequest),
    Current,
}

impl PreviewPlan {
    fn resolve(profile: Option<DeviceProfile>, request: Option<FormatRequest>) -> Self {
        match (profile, request) {
            (Some(profile), request) => Self::Registered {
                request: request.unwrap_or(profile.capture),
                pipeline: profile.pipeline,
            },
            (None, Some(request)) => Self::Explicit(request),
            (None, None) => Self::Current,
        }
    }

    fn request(&self) -> Option<&FormatRequest> {
        match self {
            Self::Registered { request, .. } | Self::Explicit(request) => Some(request),
            Self::Current => None,
        }
    }

    fn into_requested_format(self, spec: &CaptureSpec) -> FormatRequest {
        match self {
            Self::Registered { request, .. } | Self::Explicit(request) => request,
            Self::Current => spec.to_request(),
        }
    }

    fn pipeline_config(&self, fourcc: &str) -> Cow<'_, PipelineConfig> {
        match self {
            Self::Registered { pipeline, .. } => Cow::Borrowed(pipeline),
            Self::Explicit(_) | Self::Current => Cow::Owned(PipelineConfig::generic(fourcc)),
        }
    }

    fn validate_format(&self, fourcc: &str) -> Result<()> {
        Pipeline::validate(&self.pipeline_config(fourcc), fourcc)
    }

    fn build_pipeline(&self, spec: &CaptureSpec) -> Result<Pipeline> {
        Pipeline::build(&self.pipeline_config(&spec.fourcc), spec)
    }
}

impl Camera {
    pub(super) fn stop_preview(&mut self) -> Result<()> {
        self.cancel_control_scan();
        self.preview_publisher.send_replace(Output::default());
        self.frame_slot.clear();
        if let Some(session) = self.session.take() {
            self.last_diagnostics = session.snapshot();
        }
        if let Some(selection) = &mut self.selection
            && let Err(error) = selection.device.stop()
        {
            self.drop_selection();
            return Err(error).context("stop preview; device selection revoked");
        }
        Ok(())
    }

    pub(super) fn start_preview(&mut self, request: Option<FormatRequest>) -> Result<()> {
        let (plan, parameter_scope) = self.prepare_preview(request)?;
        self.stop_preview()?;
        self.last_diagnostics = Diagnostics::default();

        let (spec, mut pipeline) = match self.open_preview(&plan) {
            Ok(opened) => opened,
            Err(error) => {
                return match self.stop_preview() {
                    Ok(()) => Err(error),
                    Err(cleanup) => Err(error.context(format!("cleanup also failed: {cleanup:#}"))),
                };
            }
        };
        let requested = plan.into_requested_format(&spec);
        self.last_error = None;
        if !pipeline.parameters().is_empty() {
            self.restore_parameter_overrides(&parameter_scope, &mut pipeline);
        }
        let session_id = self.issue_id();
        self.preview_publisher.send_replace(Output {
            session_id: Some(session_id),
            ..Output::default()
        });
        self.session = Some(Arc::new(Session::new(
            session_id, requested, spec, pipeline,
        )));
        Ok(())
    }

    fn prepare_preview(
        &mut self,
        request: Option<FormatRequest>,
    ) -> Result<(PreviewPlan, ParameterScope)> {
        let selection = self.selection.as_ref().context("no device selected")?;
        anyhow::ensure!(
            selection.snapshot.capabilities.can_stream,
            "node has no supported capture buffer type or streaming I/O"
        );
        let profile = self.inventory.device_profile(selection.identity)?;
        anyhow::ensure!(
            selection.snapshot.profile_error.is_none()
                && selection.profile.as_ref().map(|profile| &profile.name)
                    == profile.as_ref().map(|profile| &profile.name),
            "camera profile changed; select the node again"
        );
        let parameter_scope = selection.parameter_scope();
        let plan = PreviewPlan::resolve(profile, request);
        if let Some(request) = plan.request() {
            validate_format(request)?;
            plan.validate_format(&request.fourcc)?;
        } else {
            let current = selection.device.current_capture_spec();
            let spec = self.track_device_error(current)?;
            plan.validate_format(&spec.fourcc).context(
                "current format cannot be previewed; choose MJPG, YUYV, GREY or RGB3 in /api/start",
            )?;
        }
        Ok((plan, parameter_scope))
    }

    fn open_preview(&mut self, plan: &PreviewPlan) -> Result<(CaptureSpec, Pipeline)> {
        let device = &mut self
            .selection
            .as_mut()
            .context("device selection lost")?
            .device;
        let result = device.start(plan.request()).context("start V4L2 preview");
        let spec = self.track_device_error(result)?;
        let pipeline = plan.build_pipeline(&spec)?;
        Ok((spec, pipeline))
    }

    fn restore_parameter_overrides(&mut self, scope: &ParameterScope, pipeline: &mut Pipeline) {
        if let Some(overrides) = self.parameter_overrides.get_mut(scope) {
            let mut reset = Vec::new();
            overrides.retain(|(instance, parameter), value| {
                if let Err(error) = pipeline.set_parameter(instance, parameter, value.clone()) {
                    let actual = pipeline
                        .parameters()
                        .into_iter()
                        .find(|entry| {
                            entry.instance_id == *instance && entry.parameter_id == *parameter
                        })
                        .map(|entry| entry.value);
                    reset.push(format!(
                        "{instance}/{parameter} reset to {actual:?}: {error:#}"
                    ));
                    return false;
                }
                true
            });
            if !reset.is_empty() {
                self.last_error = Some(reset.join("; "));
            }
        }
    }

    pub(super) fn poll_frame(&mut self) {
        let (Some(session), Some(selection)) = (&self.session, &mut self.selection) else {
            return;
        };
        match selection.device.capture(CAPTURE_POLL_TIMEOUT_MS) {
            Ok(CaptureEvent::Frame(frame)) => {
                let now = Instant::now();
                let mut diagnostics = lock(&session.diagnostics);
                diagnostics.captured_count += 1;
                diagnostics.capture_rate.record(now);
                diagnostics.last_capture_unix_ms = Some(unix_ms());
                diagnostics.last_sequence = Some(frame.sequence);
                drop(diagnostics);
                self.frame_slot.replace(session, frame);
            }
            Ok(CaptureEvent::Timeout) => {}
            Ok(CaptureEvent::DriverError { sequence }) => {
                Self::record_invalid_buffer(session, sequence, "V4L2_BUF_FLAG_ERROR");
            }
            Ok(CaptureEvent::Empty { sequence }) => {
                Self::record_invalid_buffer(session, sequence, "zero bytes used");
            }
            Err(error) => {
                let reason = format!("capture failed: {error:#}");
                lock(&session.diagnostics).last_capture_error = Some(reason.clone());
                if self.track_device_error(Err::<(), _>(error)).is_err() && self.session.is_some() {
                    let cleanup = self.stop_preview();
                    self.last_error = Some(match cleanup {
                        Ok(()) => reason,
                        Err(error) => format!("{reason}; additionally {error:#}"),
                    });
                }
            }
        }
    }

    fn record_invalid_buffer(session: &Session, sequence: u32, reason: &str) {
        let mut diagnostics = lock(&session.diagnostics);
        diagnostics.invalid_capture_count += 1;
        diagnostics.last_capture_error =
            Some(format!("discarded capture buffer {sequence}: {reason}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mjpg_spec() -> CaptureSpec {
        CaptureSpec {
            fourcc: "MJPG".into(),
            width: 640,
            height: 480,
            stride_bytes: 0,
            size_bytes: 640 * 480,
            interval: None,
        }
    }

    #[test]
    fn registered_preview_keeps_its_pipeline_with_an_explicit_request() {
        let spec = mjpg_spec();
        let profile = DeviceProfile {
            name: "camera".into(),
            capture: FormatRequest {
                fourcc: "YUYV".into(),
                ..spec.to_request()
            },
            pipeline: PipelineConfig::generic("YUYV"),
        };
        let default = PreviewPlan::resolve(Some(profile.clone()), None);
        assert_eq!(default.request().unwrap().fourcc, "YUYV");
        assert!(default.validate_format("YUYV").is_ok());

        let explicit = PreviewPlan::resolve(Some(profile), Some(spec.to_request()));
        assert_eq!(explicit.request().unwrap().fourcc, "MJPG");
        assert!(explicit.validate_format("MJPG").is_err());
    }

    #[test]
    fn explicit_generic_preview_builds_for_the_negotiated_fourcc() {
        let spec = mjpg_spec();
        let request = FormatRequest {
            fourcc: "YUYV".into(),
            ..spec.to_request()
        };
        let plan = PreviewPlan::resolve(None, Some(request));
        assert!(plan.validate_format("YUYV").is_ok());
        assert!(plan.build_pipeline(&spec).unwrap().parameters().is_empty());
        assert_eq!(plan.into_requested_format(&spec).fourcc, "YUYV");
    }

    #[test]
    fn current_preview_uses_the_driver_format_without_a_request() {
        let spec = mjpg_spec();
        let plan = PreviewPlan::resolve(None, None);
        assert!(plan.request().is_none());
        assert!(plan.validate_format("MJPG").is_ok());
        assert!(plan.validate_format("NV12").is_err());
        let reported = plan.into_requested_format(&spec);
        assert_eq!(reported.fourcc, spec.fourcc);
        assert_eq!((reported.width, reported.height), (spec.width, spec.height));
    }
}
