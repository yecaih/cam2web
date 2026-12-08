use super::error_reply;
use crate::{
    runtime::{Command, ControlValue, Failure, PreviewTarget, Service, Target, ViewId},
    v4l::{ControlGroup, FormatRequest},
};
use axum::{
    Json, Router,
    extract::{Query, State, rejection::JsonRejection},
    http::{StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use futures_util::{Stream, stream};
use serde::Deserialize;
use serde_json::{Value, json};
use std::convert::Infallible;
use std::time::Duration;
use tokio::sync::broadcast::{Receiver, error::RecvError};

pub(super) fn routes() -> Router<Service> {
    Router::new()
        .route("/api/session", post(create_view))
        .route("/api/claim", post(claim))
        .route("/api/heartbeat", post(heartbeat))
        .route("/api/release", post(release))
        .route("/api/nodes", get(nodes))
        .route("/api/nodes/events", get(node_events))
        .route("/api/status", get(status))
        .route("/api/select", post(select))
        .route("/api/start", post(start))
        .route("/api/stop", post(stop))
        .route("/api/intervals", post(intervals))
        .route("/api/controls", get(user_controls))
        .route("/api/control-values", post(control_values))
        .route("/api/control", post(user_control))
        .route("/api/camera-controls", get(camera_controls))
        .route("/api/camera-control", post(camera_control))
        .route("/api/parameters", get(parameters))
        .route("/api/parameter", post(parameter))
        .route("/api/metadata", get(metadata))
}

#[derive(Deserialize)]
struct ViewQuery {
    view: u64,
}

#[derive(Deserialize, Default)]
struct CreateViewRequest {
    #[serde(default)]
    instance: Option<String>,
}

async fn create_view(
    State(service): State<Service>,
    payload: JsonRequest<CreateViewRequest>,
) -> Response {
    let instance = match payload {
        Ok(Json(request)) => request.instance,
        Err(error) => return error_reply(error.status(), error.body_text()),
    };
    match service.create_view(instance.as_deref()) {
        Ok(view) => (
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({"view_id": view})),
        )
            .into_response(),
        Err(failure) => failure_reply(failure),
    }
}

#[derive(Deserialize)]
struct ViewRequest {
    view: ViewId,
    #[serde(default)]
    instance: Option<String>,
    #[serde(default)]
    grace_s: u64,
}

#[derive(Deserialize)]
struct ClaimRequest {
    view: ViewId,
    instance: String,
    previous_instance: Option<String>,
}

async fn claim(State(service): State<Service>, payload: JsonRequest<ClaimRequest>) -> Response {
    match payload {
        Ok(Json(request)) => match service.claim_view(
            request.view,
            &request.instance,
            request.previous_instance.as_deref(),
        ) {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(failure) => failure_reply(failure),
        },
        Err(error) => error_reply(error.status(), error.body_text()),
    }
}

async fn heartbeat(State(service): State<Service>, payload: JsonRequest<ViewRequest>) -> Response {
    match payload {
        Ok(Json(request)) => match service.subscribe(request.view, request.instance.as_deref()) {
            Ok(_) => StatusCode::NO_CONTENT.into_response(),
            Err(failure) => failure_reply(failure),
        },
        Err(error) => error_reply(error.status(), error.body_text()),
    }
}

async fn release(State(service): State<Service>, payload: JsonRequest<ViewRequest>) -> Response {
    match payload {
        Ok(Json(request)) => {
            service
                .release_view(
                    request.view,
                    request.instance.as_deref(),
                    Duration::from_secs(request.grace_s),
                )
                .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => error_reply(error.status(), error.body_text()),
    }
}

async fn nodes(State(service): State<Service>, Query(view): Query<ViewQuery>) -> Response {
    reply(&service, view.view, Command::Nodes).await
}
async fn node_events(State(service): State<Service>, Query(view): Query<ViewQuery>) -> Response {
    let events = match service.subscribe_node_events(view.view) {
        Ok(events) => events,
        Err(failure) => return failure_reply(failure),
    };
    (
        [(header::CACHE_CONTROL, "no-store")],
        Sse::new(node_stream(events)).keep_alive(KeepAlive::default()),
    )
        .into_response()
}

fn node_stream(events: Receiver<()>) -> impl Stream<Item = Result<Event, Infallible>> {
    stream::unfold(events, |mut events| async move {
        loop {
            match events.recv().await {
                Ok(()) => {
                    let event = Event::default().event("nodes").data("changed");
                    return Some((Ok(event), events));
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return None,
            }
        }
    })
}

async fn status(State(service): State<Service>, Query(view): Query<ViewQuery>) -> Response {
    reply(&service, view.view, Command::Status).await
}
async fn metadata(State(service): State<Service>, Query(view): Query<ViewQuery>) -> Response {
    let output = match service.subscribe(view.view, None) {
        Ok(output) => output,
        Err(failure) => return failure_reply(failure),
    };
    let output = output.borrow();
    let payload = match output.tof_metadata {
        Some(pair) => json!({
            "session_id": output.session_id,
            "sources": ["himax_tof"],
            "himax_tof": pair,
        }),
        None => json!({"session_id": output.session_id, "sources": []}),
    };
    ([(header::CACHE_CONTROL, "no-store")], Json(payload)).into_response()
}
async fn user_controls(State(service): State<Service>, Query(view): Query<ViewQuery>) -> Response {
    reply_result(
        service
            .request_controls(view.view, ControlGroup::User)
            .await,
    )
}
async fn camera_controls(
    State(service): State<Service>,
    Query(view): Query<ViewQuery>,
) -> Response {
    reply_result(
        service
            .request_controls(view.view, ControlGroup::Camera)
            .await,
    )
}
async fn control_values(
    State(service): State<Service>,
    Query(view): Query<ViewQuery>,
    payload: JsonRequest<Target>,
) -> Response {
    match payload {
        Ok(Json(target)) => reply_result(service.request_control_values(view.view, target).await),
        Err(error) => error_reply(error.status(), error.body_text()),
    }
}
async fn parameters(State(service): State<Service>, Query(view): Query<ViewQuery>) -> Response {
    reply(&service, view.view, Command::Parameters).await
}

#[derive(Deserialize)]
struct SelectRequest {
    node_id: String,
}
#[derive(Deserialize)]
struct StartPreviewRequest {
    #[serde(flatten)]
    target: Target,
    format: Option<FormatRequest>,
}
#[derive(Deserialize)]
struct FrameIntervalsRequest {
    #[serde(flatten)]
    target: Target,
    format: FormatRequest,
}
#[derive(Deserialize)]
struct SetControlRequest {
    #[serde(flatten)]
    target: Target,
    id: u32,
    value: ControlValue,
}
#[derive(Deserialize)]
struct SetParameterRequest {
    #[serde(flatten)]
    target: PreviewTarget,
    instance_id: String,
    parameter_id: String,
    value: Value,
}

async fn select(
    State(service): State<Service>,
    Query(view): Query<ViewQuery>,
    payload: JsonRequest<SelectRequest>,
) -> Response {
    dispatch_json_command(&service, view.view, payload, |request| {
        Command::Select(request.node_id)
    })
    .await
}
async fn start(
    State(service): State<Service>,
    Query(view): Query<ViewQuery>,
    payload: JsonRequest<StartPreviewRequest>,
) -> Response {
    dispatch_json_command(&service, view.view, payload, |request| {
        Command::Start(request.target, request.format)
    })
    .await
}
async fn stop(
    State(service): State<Service>,
    Query(view): Query<ViewQuery>,
    payload: JsonRequest<PreviewTarget>,
) -> Response {
    dispatch_json_command(&service, view.view, payload, Command::Stop).await
}
async fn intervals(
    State(service): State<Service>,
    Query(view): Query<ViewQuery>,
    payload: JsonRequest<FrameIntervalsRequest>,
) -> Response {
    dispatch_json_command(&service, view.view, payload, |request| {
        Command::Intervals(request.target, request.format)
    })
    .await
}
async fn user_control(
    State(service): State<Service>,
    Query(view): Query<ViewQuery>,
    payload: JsonRequest<SetControlRequest>,
) -> Response {
    set_control(&service, view.view, payload, ControlGroup::User).await
}
async fn camera_control(
    State(service): State<Service>,
    Query(view): Query<ViewQuery>,
    payload: JsonRequest<SetControlRequest>,
) -> Response {
    set_control(&service, view.view, payload, ControlGroup::Camera).await
}
async fn set_control(
    service: &Service,
    view: ViewId,
    payload: JsonRequest<SetControlRequest>,
    group: ControlGroup,
) -> Response {
    dispatch_json_command(service, view, payload, |request| {
        Command::Control(group, request.target, request.id, request.value)
    })
    .await
}
async fn parameter(
    State(service): State<Service>,
    Query(view): Query<ViewQuery>,
    payload: JsonRequest<SetParameterRequest>,
) -> Response {
    dispatch_json_command(&service, view.view, payload, |request| {
        Command::Parameter(
            request.target,
            request.instance_id,
            request.parameter_id,
            request.value,
        )
    })
    .await
}

type JsonRequest<T> = Result<Json<T>, JsonRejection>;

async fn dispatch_json_command<T>(
    service: &Service,
    view: ViewId,
    payload: JsonRequest<T>,
    command: impl FnOnce(T) -> Command,
) -> Response {
    match payload {
        Ok(Json(request)) => reply(service, view, command(request)).await,
        Err(error) => error_reply(error.status(), error.body_text()),
    }
}

async fn reply(service: &Service, view: ViewId, command: Command) -> Response {
    reply_result(service.request(view, command).await)
}

fn failure_reply(failure: Failure) -> Response {
    reply_result(Err(failure))
}

fn reply_result(result: Result<Value, Failure>) -> Response {
    match result {
        Ok(payload) => ([(header::CACHE_CONTROL, "no-store")], Json(payload)).into_response(),
        Err(Failure::Invalid(error)) => error_reply(StatusCode::UNPROCESSABLE_ENTITY, error),
        Err(Failure::Stale) => error_reply(
            StatusCode::CONFLICT,
            "selection or preview changed; reload state before trying again",
        ),
        Err(Failure::Unavailable) => error_reply(
            StatusCode::SERVICE_UNAVAILABLE,
            "camera command queue is busy or offline",
        ),
        Err(Failure::Expired) => {
            error_reply(StatusCode::GONE, "view session expired; reload the page")
        }
        Err(Failure::Foreign) => error_reply(
            StatusCode::FORBIDDEN,
            "view session belongs to another page; open a new session",
        ),
    }
}
