use super::{
    Command, ControlRead, Failure, Output, Reply, Request,
    camera::Camera,
    handoff::{LatestFrameSlot, run_processor},
    session::lock,
};
use crate::config::DeviceProfile;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    time::timeout,
};

pub type ViewId = u64;

const VIEW_TTL: Duration = Duration::from_secs(120);
const REAP_INTERVAL: Duration = Duration::from_secs(5);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

pub(super) struct Views {
    profiles: Vec<DeviceProfile>,
    entries: Mutex<HashMap<ViewId, Arc<ViewHandle>>>,
    owners: Arc<NodeOwners>,
    last_id: AtomicU64,
}

impl Views {
    pub(super) fn new(profiles: Vec<DeviceProfile>) -> Arc<Self> {
        Arc::new(Self {
            profiles,
            entries: Mutex::new(HashMap::new()),
            owners: Arc::new(NodeOwners::default()),
            last_id: AtomicU64::new(0),
        })
    }

    pub(super) fn spawn_reaper(self: &Arc<Self>) {
        let views = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(REAP_INTERVAL);
            loop {
                ticker.tick().await;
                views.reap().await;
            }
        });
    }

    pub(super) fn create(self: &Arc<Self>, instance: Option<&str>) -> Result<ViewId, Failure> {
        let id = self.last_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (commands, requests) = mpsc::channel(16);
        let (publisher, output) = watch::channel(Output::default());
        let frame_slot = Arc::new(LatestFrameSlot::default());
        let processing_slot = Arc::clone(&frame_slot);
        let processed_frames = publisher.clone();
        thread::Builder::new()
            .name(format!("cam2web-process-{id}"))
            .spawn(move || run_processor(&processing_slot, &processed_frames))
            .map_err(|error| Failure::Invalid(format!("spawn processor: {error}")))?;
        let capture_slot = Arc::clone(&frame_slot);
        let profiles = self.profiles.clone();
        let owners = Arc::clone(&self.owners);
        if let Err(error) = thread::Builder::new()
            .name(format!("cam2web-view-{id}"))
            .spawn(move || Camera::new(profiles, capture_slot, publisher, id, owners).run(requests))
        {
            frame_slot.close();
            return Err(Failure::Invalid(format!("spawn view: {error}")));
        }
        lock(&self.entries).insert(
            id,
            Arc::new(ViewHandle {
                commands,
                output,
                last_seen: Mutex::new(Instant::now()),
                instance: Mutex::new(instance.map(str::to_owned)),
                retire_at: Mutex::new(None),
                streams: AtomicUsize::new(0),
            }),
        );
        Ok(id)
    }

    pub(super) fn get(&self, id: ViewId) -> Option<Arc<ViewHandle>> {
        self.get_for_instance(id, None).ok()
    }

    pub(super) fn get_for_instance(
        &self,
        id: ViewId,
        instance: Option<&str>,
    ) -> Result<Arc<ViewHandle>, Failure> {
        let entries = lock(&self.entries);
        let handle = entries.get(&id).ok_or(Failure::Expired)?;
        if !handle.matches_instance(instance) {
            return Err(Failure::Foreign);
        }
        handle.reactivate();
        Ok(Arc::clone(handle))
    }

    pub(super) fn claim(
        &self,
        id: ViewId,
        instance: &str,
        previous_instance: Option<&str>,
    ) -> Result<(), Failure> {
        let entries = lock(&self.entries);
        let handle = entries.get(&id).ok_or(Failure::Expired)?;
        let mut current = lock(&handle.instance);
        let can_claim = match previous_instance {
            Some(previous) => current.as_deref() == Some(previous),
            None => current.is_none() || lock(&handle.retire_at).is_some(),
        };
        if current.as_deref() != Some(instance) && !can_claim {
            return Err(Failure::Foreign);
        }
        *current = Some(instance.to_owned());
        handle.reactivate();
        Ok(())
    }

    pub(super) fn subscribe_owners(&self) -> broadcast::Receiver<()> {
        self.owners.subscribe()
    }

    pub(super) async fn release(&self, id: ViewId, instance: Option<&str>, grace: Duration) {
        let removed = {
            let mut entries = lock(&self.entries);
            let Some(handle) = entries
                .get(&id)
                .filter(|handle| handle.matches_instance(instance))
            else {
                return;
            };
            if !grace.is_zero() {
                *lock(&handle.retire_at) = Some(Instant::now() + grace);
                return;
            }
            entries.remove(&id)
        };
        if let Some(handle) = removed {
            handle.shutdown().await;
        }
    }

    async fn reap(&self) {
        let expired: Vec<_> = lock(&self.entries)
            .extract_if(|_, handle| !handle.is_alive() || handle.retire_due())
            .map(|(_, handle)| handle)
            .collect();
        for handle in expired {
            handle.shutdown().await;
        }
    }
}

pub(super) struct ViewHandle {
    commands: mpsc::Sender<Request>,
    output: watch::Receiver<Output>,
    last_seen: Mutex<Instant>,
    instance: Mutex<Option<String>>,
    retire_at: Mutex<Option<Instant>>,
    streams: AtomicUsize,
}

impl ViewHandle {
    pub(super) fn output(&self) -> watch::Receiver<Output> {
        self.output.clone()
    }

    pub(super) fn stream(self: &Arc<Self>) -> StreamGuard {
        self.streams.fetch_add(1, Ordering::Relaxed);
        StreamGuard {
            handle: Arc::clone(self),
        }
    }

    pub(super) async fn request(&self, command: Command) -> Reply {
        self.send(|sender| Request::Command(command, sender)).await
    }

    pub(super) async fn request_controls(&self, read: ControlRead) -> Reply {
        self.send(|sender| Request::Controls(read, sender)).await
    }

    async fn send(&self, request: impl FnOnce(super::Responder) -> Request) -> Reply {
        let (sender, reply) = oneshot::channel();
        self.commands
            .try_send(request(sender))
            .map_err(|_| Failure::Unavailable)?;
        reply.await.map_err(|_| Failure::Unavailable)?
    }

    fn matches_instance(&self, instance: Option<&str>) -> bool {
        instance.is_none_or(|instance| {
            lock(&self.instance)
                .as_deref()
                .is_none_or(|owner| owner == instance)
        })
    }

    fn reactivate(&self) {
        self.touch();
        *lock(&self.retire_at) = None;
    }

    fn touch(&self) {
        *lock(&self.last_seen) = Instant::now();
    }

    fn is_alive(&self) -> bool {
        self.streams.load(Ordering::Relaxed) > 0 || lock(&self.last_seen).elapsed() < VIEW_TTL
    }

    fn retire_due(&self) -> bool {
        lock(&self.retire_at).is_some_and(|at| at <= Instant::now())
    }

    async fn shutdown(&self) {
        let (sender, reply) = oneshot::channel();
        let request = Request::Command(Command::Shutdown, sender);
        if timeout(SHUTDOWN_TIMEOUT, self.commands.send(request))
            .await
            .is_ok()
        {
            let _ = timeout(SHUTDOWN_TIMEOUT, reply).await;
        }
    }
}

pub struct StreamGuard {
    handle: Arc<ViewHandle>,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.handle.streams.fetch_sub(1, Ordering::Relaxed);
        self.handle.touch();
    }
}

pub(super) struct NodeOwners {
    owners: Mutex<HashMap<String, ViewId>>,
    changes: broadcast::Sender<()>,
}

impl Default for NodeOwners {
    fn default() -> Self {
        Self {
            owners: Mutex::new(HashMap::new()),
            changes: broadcast::channel(8).0,
        }
    }
}

impl NodeOwners {
    pub(crate) fn acquire(&self, node_id: &str, view: ViewId) -> bool {
        let mut owners = lock(&self.owners);
        match owners.get(node_id) {
            Some(owner) if *owner != view => false,
            Some(_) => true,
            None => {
                owners.insert(node_id.to_owned(), view);
                drop(owners);
                self.changed();
                true
            }
        }
    }

    pub(crate) fn release(&self, node_id: &str, view: ViewId) {
        let mut owners = lock(&self.owners);
        if owners.get(node_id) == Some(&view) {
            owners.remove(node_id);
            drop(owners);
            self.changed();
        }
    }

    pub(crate) fn owner(&self, node_id: &str) -> Option<ViewId> {
        lock(&self.owners).get(node_id).copied()
    }

    pub(crate) fn release_view(&self, view: ViewId) {
        let mut owners = lock(&self.owners);
        let before = owners.len();
        owners.retain(|_, owner| *owner != view);
        let released = owners.len() != before;
        drop(owners);
        if released {
            self.changed();
        }
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<()> {
        self.changes.subscribe()
    }

    fn changed(&self) {
        let _ = self.changes.send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_is_owned_by_one_view_at_a_time() {
        let owners = NodeOwners::default();
        assert!(owners.acquire("/dev/video0", 1));
        assert!(!owners.acquire("/dev/video0", 2));
        assert!(owners.acquire("/dev/video0", 1));
        owners.release("/dev/video0", 2);
        assert_eq!(owners.owner("/dev/video0"), Some(1));
        owners.release("/dev/video0", 1);
        assert!(owners.acquire("/dev/video0", 2));
    }

    #[tokio::test]
    async fn shutting_a_view_down_removes_it() {
        let views = Views::new(Vec::new());
        let id = views.create(None).unwrap();
        assert!(views.get(id).is_some());
        views.release(id, None, Duration::ZERO).await;
        assert!(views.get(id).is_none());
    }

    #[tokio::test]
    async fn reaper_removes_idle_views() {
        let views = Views::new(Vec::new());
        let id = views.create(None).unwrap();
        *lock(&views.entries.lock().unwrap()[&id].last_seen) =
            Instant::now() - VIEW_TTL - Duration::from_secs(1);
        views.reap().await;
        assert!(views.get(id).is_none());
    }

    #[tokio::test]
    async fn retired_views_survive_the_grace_and_activity() {
        let views = Views::new(Vec::new());
        let id = views.create(None).unwrap();
        views.release(id, None, Duration::from_secs(30)).await;
        views.reap().await;
        assert!(views.get(id).is_some());
        views.release(id, None, Duration::from_secs(30)).await;
        *lock(&views.entries.lock().unwrap()[&id].retire_at) =
            Some(Instant::now() - Duration::from_secs(1));
        views.reap().await;
        assert!(views.get(id).is_none());
    }

    #[tokio::test]
    async fn reload_claims_active_view_before_release_arrives() {
        let views = Views::new(Vec::new());
        let id = views.create(Some("old")).unwrap();
        assert!(views.owners.acquire("/dev/video0", id));
        assert!(matches!(
            views.claim(id, "new", None),
            Err(Failure::Foreign)
        ));

        views.claim(id, "new", Some("old")).unwrap();
        views.claim(id, "new", Some("old")).unwrap();
        views
            .release(id, Some("old"), Duration::from_secs(15))
            .await;
        views.release(id, Some("old"), Duration::ZERO).await;
        assert!(lock(&lock(&views.entries)[&id].retire_at).is_none());
        assert!(matches!(
            views.claim(id, "another", Some("old")),
            Err(Failure::Foreign)
        ));
        assert!(views.get_for_instance(id, Some("new")).is_ok());
        assert_eq!(views.owners.owner("/dev/video0"), Some(id));
        views.release(id, Some("new"), Duration::ZERO).await;
    }

    #[tokio::test]
    async fn reload_clears_grace_when_release_arrives_first() {
        let views = Views::new(Vec::new());
        let id = views.create(Some("old")).unwrap();
        views
            .release(id, Some("old"), Duration::from_secs(15))
            .await;

        assert!(matches!(
            views.get_for_instance(id, Some("foreign")),
            Err(Failure::Foreign)
        ));
        assert!(lock(&lock(&views.entries)[&id].retire_at).is_some());
        views.claim(id, "new", Some("old")).unwrap();
        assert!(lock(&lock(&views.entries)[&id].retire_at).is_none());
        views.release(id, Some("new"), Duration::ZERO).await;
    }

    #[test]
    fn releasing_a_view_frees_only_its_nodes() {
        let owners = NodeOwners::default();
        assert!(owners.acquire("/dev/video0", 1));
        assert!(owners.acquire("/dev/video1", 2));
        owners.release_view(1);
        assert_eq!(owners.owner("/dev/video0"), None);
        assert_eq!(owners.owner("/dev/video1"), Some(2));
    }
}
