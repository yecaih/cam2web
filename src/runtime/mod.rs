mod camera;
mod diagnostics;
mod discovery;
mod handoff;
mod registry;
mod session;

use crate::{
    config::DeviceProfile,
    pipeline::TofPairMetadata,
    v4l::{ControlGroup, FormatRequest},
};
use anyhow::{Result, anyhow};
use axum::body::Bytes;
use registry::Views;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use tokio::sync::{oneshot, watch};

pub use registry::{StreamGuard, ViewId};

#[derive(Deserialize)]
pub struct Target {
    node_id: String,
    selection_id: u64,
}

#[derive(Deserialize)]
pub struct PreviewTarget {
    #[serde(flatten)]
    selection: Target,
    session_id: u64,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum ControlValue {
    Integer(i64),
    Decimal(String),
}

pub enum Command {
    Nodes,
    Status,
    Select(String),
    Intervals(Target, FormatRequest),
    Parameters,
    Start(Target, Option<FormatRequest>),
    Stop(PreviewTarget),
    Control(ControlGroup, Target, u32, ControlValue),
    Parameter(PreviewTarget, String, String, Value),
    Shutdown,
}

#[derive(Debug)]
pub enum Failure {
    Invalid(String),
    Stale,
    Unavailable,
    Expired,
    Foreign,
}

impl From<anyhow::Error> for Failure {
    fn from(error: anyhow::Error) -> Self {
        Self::Invalid(format!("{error:#}"))
    }
}

type Reply = Result<Value, Failure>;
type Responder = oneshot::Sender<Reply>;

enum ControlRead {
    List(ControlGroup),
    Values(Target),
}

enum Request {
    Command(Command, Responder),
    Controls(ControlRead, Responder),
}

#[derive(Clone, Default)]
pub struct Output {
    pub session_id: Option<u64>,
    pub jpeg: Option<Bytes>,
    pub tof_metadata: Option<TofPairMetadata>,
}

#[derive(Clone)]
pub struct Service {
    views: Arc<Views>,
}

impl Service {
    pub fn spawn(profiles: Vec<DeviceProfile>) -> Result<Self> {
        let views = Views::new(profiles);
        views.spawn_reaper();
        Ok(Self { views })
    }

    pub fn create_view(&self, instance: Option<&str>) -> Result<ViewId, Failure> {
        self.views.create(instance)
    }

    pub fn claim_view(
        &self,
        view: ViewId,
        instance: &str,
        previous_instance: Option<&str>,
    ) -> Result<(), Failure> {
        self.views.claim(view, instance, previous_instance)
    }

    pub async fn release_view(&self, view: ViewId, instance: Option<&str>, grace: Duration) {
        self.views.release(view, instance, grace).await;
    }

    pub async fn request(&self, view: ViewId, command: Command) -> Reply {
        self.view(view)?.request(command).await
    }

    pub async fn request_controls(&self, view: ViewId, group: ControlGroup) -> Reply {
        self.view(view)?
            .request_controls(ControlRead::List(group))
            .await
    }

    pub async fn request_control_values(&self, view: ViewId, target: Target) -> Reply {
        self.view(view)?
            .request_controls(ControlRead::Values(target))
            .await
    }

    pub fn subscribe(
        &self,
        view: ViewId,
        instance: Option<&str>,
    ) -> Result<watch::Receiver<Output>, Failure> {
        Ok(self.views.get_for_instance(view, instance)?.output())
    }

    pub fn subscribe_node_events(
        &self,
        view: ViewId,
    ) -> Result<tokio::sync::broadcast::Receiver<()>, Failure> {
        self.view(view)?;
        Ok(self.views.subscribe_owners())
    }

    pub fn stream(&self, view: ViewId) -> Result<(watch::Receiver<Output>, StreamGuard), Failure> {
        let handle = self.view(view)?;
        let output = handle.output();
        Ok((output, handle.stream()))
    }

    fn view(&self, view: ViewId) -> Result<Arc<registry::ViewHandle>, Failure> {
        self.views.get(view).ok_or(Failure::Expired)
    }
}

fn serialize(value: impl Serialize) -> Reply {
    serde_json::to_value(value).map_err(|error| Failure::from(anyhow!(error)))
}
